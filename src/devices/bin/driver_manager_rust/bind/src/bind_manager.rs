// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::bind_node_set::BindNodeSet;
use async_trait::async_trait;
use driver_manager_node::Node;
use driver_manager_types::{BindResult, BindResultTracker, NodeType};
use fidl_fuchsia_driver_development as fdd;
use fidl_fuchsia_driver_framework as fdf;
use fidl_fuchsia_driver_index as fdi;
use fuchsia_async as fasync;
use futures::StreamExt;
use futures::channel::{mpsc, oneshot};
use log::{error, warn};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

pub type NodeBindingInfoResultCompleter = oneshot::Sender<Vec<fdd::NodeBindingInfo>>;

pub struct CompositeNodeAndDriver {
    pub driver: fdf::CompositeDriverInfo,
    pub node: Weak<Node>,
}

pub struct BindSpecResult {
    pub bound_composite_parents: Vec<fdf::CompositeParent>,
    pub completed_node_and_drivers: Vec<CompositeNodeAndDriver>,
}

#[derive(Debug)]
pub struct BindRequest {
    node_moniker: String,
    node: Weak<Node>,
    driver_url_suffix: String,
    tracker: Rc<RefCell<BindResultTracker>>,
    composite_only: bool,
}

#[async_trait(?Send)]
pub trait BindManagerBridge {
    fn box_clone(&self) -> Box<dyn BindManagerBridge>;
    fn on_binding_state_changed(&self);
    fn match_parent_specs(&self, node: &Rc<Node>) -> Vec<fdf::CompositeParent>;
    fn node_matches_any_parent_spec(
        &self,
        node: &Rc<Node>,
        parent_specs: &[fdf::ParentSpec2],
    ) -> bool;
    async fn request_match_from_driver_index(
        &self,
        args: fdi::MatchDriverArgs,
    ) -> fidl::Result<fdi::MatchDriverResult>;
    async fn start_driver(
        &self,
        node: &Rc<Node>,
        driver_info: fdf::DriverInfo,
    ) -> Result<String, zx::Status>;
    fn bind_to_parent_spec(
        &self,
        parents: &[fdf::CompositeParent],
        node: Weak<Node>,
        enable_multibind: bool,
    ) -> Result<BindSpecResult, zx::Status>;
}

pub struct BindManager {
    bridge: Box<dyn BindManagerBridge>,
    bind_node_set: RefCell<BindNodeSet>,
    pending_bind_requests: RefCell<Vec<BindRequest>>,
    pending_orphan_rebind_completers: RefCell<Vec<NodeBindingInfoResultCompleter>>,
    pending_spec_bind_filters: RefCell<Vec<fdf::ParentSpec2>>,
    weak_self: Weak<Self>,
    scope: fasync::Scope,
}

// This handle is what other parts of the driver manager will use to interact with the
// BindManager. It's a separate struct so that we can wrap the BindManager in a Mutex
// and control access.
#[derive(Clone)]
pub struct BindManagerHandle(Rc<BindManager>);

impl BindManager {
    pub fn new(bridge: Box<dyn BindManagerBridge>) -> Rc<Self> {
        Rc::new_cyclic(|weak_self| {
            let mut bind_node_set = BindNodeSet::new();
            let (sender, mut receiver) = mpsc::unbounded();
            bind_node_set.set_on_bind_state_changed(sender);

            let scope = fasync::Scope::new_with_name("bind_manager");
            let bridge_clone = bridge.box_clone();
            scope.spawn_local(async move {
                while let Some(()) = receiver.next().await {
                    bridge_clone.on_binding_state_changed();
                }
            });

            Self {
                bridge,
                bind_node_set: RefCell::new(bind_node_set),
                pending_bind_requests: RefCell::new(Vec::new()),
                pending_orphan_rebind_completers: RefCell::new(Vec::new()),
                pending_spec_bind_filters: RefCell::new(Vec::new()),
                weak_self: weak_self.clone(),
                scope,
            }
        })
    }

    pub fn bind(
        &self,
        node: &Rc<Node>,
        driver_url_suffix: &str,
        tracker: Rc<RefCell<BindResultTracker>>,
    ) {
        let request = BindRequest {
            node_moniker: node.make_component_moniker(),
            node: Rc::downgrade(node),
            driver_url_suffix: driver_url_suffix.to_string(),
            tracker,
            composite_only: false,
        };

        if self.bind_node_set.borrow().is_bind_ongoing() {
            self.pending_bind_requests.borrow_mut().push(request);
            return;
        }

        self.bind_node_set.borrow_mut().remove_orphaned_node(&node.make_component_moniker());
        self.bind_node_set.borrow_mut().start_next_bind_process();

        let weak_self = self.weak_self.clone();
        self.scope.spawn_local(async move {
            if let Some(this) = weak_self.upgrade() {
                this.bind_internal(request).await;
                this.process_pending_bind_requests();
            }
        });
    }

    pub async fn try_bind_all_available(&self) -> Vec<fdd::NodeBindingInfo> {
        if self.bind_node_set.borrow().is_bind_ongoing() {
            let (tx, rx) = oneshot::channel();
            self.pending_orphan_rebind_completers.borrow_mut().push(tx);
            return rx.await.unwrap_or_default();
        }

        if self.bind_node_set.borrow().num_of_available_nodes() == 0 {
            return vec![];
        }

        self.bind_node_set.borrow_mut().start_next_bind_process();

        let (tx, rx) = oneshot::channel();
        let tracker = Rc::new(RefCell::new(BindResultTracker::new(
            self.bind_node_set.borrow().num_of_available_nodes(),
            tx,
        )));

        self.try_bind_all_available_internal(tracker).await;
        let results = rx.await.unwrap_or_default();
        self.process_pending_bind_requests();
        results
    }

    fn collect_matching_available_requests(
        &self,
        parent_specs: &[fdf::ParentSpec2],
    ) -> Vec<(String, Weak<Node>, bool)> {
        let candidates: Vec<(Weak<Node>, bool)> = {
            let node_set = self.bind_node_set.borrow();
            if node_set.num_of_available_nodes() == 0 {
                return Vec::new();
            }
            node_set
                .current_multibind_nodes()
                .into_values()
                .map(|node_weak| (node_weak, true))
                .chain(
                    node_set
                        .current_orphaned_nodes()
                        .into_values()
                        .map(|node_weak| (node_weak, false)),
                )
                .collect()
        };

        candidates
            .into_iter()
            .filter_map(|(node_weak, composite_only)| {
                let node = node_weak.upgrade()?;
                self.bridge
                    .node_matches_any_parent_spec(&node, parent_specs)
                    .then(|| (node.make_component_moniker(), node_weak, composite_only))
            })
            .collect()
    }

    pub async fn try_bind_for_parent_specs(&self, parent_specs: &[fdf::ParentSpec2]) {
        if parent_specs.is_empty() {
            return;
        }

        if self.bind_node_set.borrow().is_bind_ongoing() {
            self.pending_spec_bind_filters.borrow_mut().extend(parent_specs.iter().cloned());
            return;
        }

        let matched = self.collect_matching_available_requests(parent_specs);
        if matched.is_empty() {
            return;
        }

        self.bind_node_set.borrow_mut().start_next_bind_process();

        let (tx, rx) = oneshot::channel();
        let tracker = Rc::new(RefCell::new(BindResultTracker::new(matched.len(), tx)));
        for (node_moniker, node, composite_only) in matched {
            let request = BindRequest {
                node_moniker,
                node,
                driver_url_suffix: String::new(),
                tracker: tracker.clone(),
                composite_only,
            };
            self.bind_internal(request).await;
        }
        let _ = rx.await;
        self.process_pending_bind_requests();
    }

    async fn bind_internal(&self, request: BindRequest) {
        assert!(self.bind_node_set.borrow().is_bind_ongoing());
        let node = match request.node.upgrade() {
            Some(node) => node,
            None => {
                warn!("Node was freed before bind request is processed. {}", request.node_moniker);
                request.tracker.borrow_mut().report_no_bind();
                return;
            }
        };

        let composite_parents = if request.driver_url_suffix.is_empty() {
            self.bridge.match_parent_specs(&node)
        } else {
            Vec::new()
        };

        let bind_result = if !composite_parents.is_empty() {
            match self.bind_node_to_spec(&node, &composite_parents).await {
                Ok(bound_parents) => BindResult::Composite(bound_parents),
                Err(_) => BindResult::NotBound,
            }
        } else if request.composite_only
            || (request.driver_url_suffix.is_empty() && *node.node_type() != NodeType::Normal)
        {
            BindResult::NotBound
        } else {
            let mut args =
                fdi::MatchDriverArgs { name: Some(node.name().to_string()), ..Default::default() };

            if *node.node_type() == NodeType::Normal
                && let Some(props) = node.get_node_properties(None)
            {
                args.properties = Some(props);
            }

            if !request.driver_url_suffix.is_empty() {
                args.driver_url_suffix = Some(request.driver_url_suffix.clone());
            }

            let result = self.bridge.request_match_from_driver_index(args).await;

            let Some(node) = request.node.upgrade() else {
                warn!("Node was freed before it could be bound");
                request.tracker.borrow_mut().report_no_bind();
                return;
            };

            self.bind_node_to_result(&node, result, true).await
        };

        let node_moniker = node.make_component_moniker();

        if !bind_result.is_bound()
            && !request.composite_only
            && !self.bind_node_set.borrow().multibind_contains(&node_moniker)
        {
            self.bind_node_set.borrow_mut().add_orphaned_node(&node);
        } else {
            self.bind_node_set.borrow_mut().remove_orphaned_node(&node_moniker);
        }

        if bind_result.is_bound() {
            if let Some(url) = bind_result.driver_url() {
                request.tracker.borrow_mut().report_successful_bind_driver(&node_moniker, url);
            } else if let Some(parents) = bind_result.composite_parents() {
                request
                    .tracker
                    .borrow_mut()
                    .report_successful_bind_composite(&node_moniker, parents);
            } else {
                error!("Unknown bind result type for {}.", node_moniker);
                request.tracker.borrow_mut().report_no_bind();
            }
        } else {
            request.tracker.borrow_mut().report_no_bind();
        }
    }

    async fn bind_node_to_result(
        &self,
        node: &Rc<Node>,
        result: fidl::Result<fdi::MatchDriverResult>,
        has_tracker: bool,
    ) -> BindResult {
        let matched_driver = match result {
            Ok(res) => res,
            Err(e) => {
                if let fidl::Error::ClientChannelClosed { epitaph, .. } = e {
                    if epitaph != zx::Status::NOT_FOUND || !has_tracker {
                        warn!(
                            "Failed to match Node '{}': {}",
                            node.make_component_moniker(),
                            epitaph
                        );
                    }
                } else {
                    error!("Failed to call match Node '{}': {}", node.name(), e);
                }
                return BindResult::NotBound;
            }
        };

        match matched_driver {
            fdi::MatchDriverResult::Driver(driver_info) => {
                if self.bind_node_set.borrow().multibind_contains(&node.make_component_moniker()) {
                    return BindResult::NotBound;
                }
                match self.bridge.start_driver(node, driver_info).await {
                    Ok(url) => BindResult::Driver(url),
                    Err(e) => {
                        error!("Failed to start driver '{}': {}", node.name(), e);
                        BindResult::NotBound
                    }
                }
            }
            _ => {
                warn!("Unknown MatchDriverResult variant");
                BindResult::NotBound
            }
        }
    }

    async fn bind_node_to_spec(
        &self,
        node: &Rc<Node>,
        parents: &[fdf::CompositeParent],
    ) -> Result<Vec<fdf::CompositeParent>, zx::Status> {
        if node.can_multibind_composites {
            self.bind_node_set.borrow_mut().add_or_move_multibind_node(node);
        }

        let result = self.bridge.bind_to_parent_spec(
            parents,
            Rc::downgrade(node),
            node.can_multibind_composites,
        );
        if let Err(e) = &result {
            if *e != zx::Status::NOT_FOUND {
                error!("Failed to bind node '{}' to any of the matched parent specs.", node.name());
            }
            node.on_match_error(*e);
            return result.map(|_| vec![]);
        }
        let result = result?;

        for composite in result.completed_node_and_drivers {
            let composite_node = composite.node.upgrade().expect("Composite node freed before use");
            if let Err(e) = self
                .bridge
                .start_driver(&composite_node, composite.driver.driver_info.unwrap())
                .await
            {
                error!("Failed to start driver '{}': {}", node.name(), e);
            }
        }

        Ok(result.bound_composite_parents)
    }

    async fn try_bind_all_available_internal(&self, tracker: Rc<RefCell<BindResultTracker>>) {
        assert!(self.bind_node_set.borrow().is_bind_ongoing());
        if self.bind_node_set.borrow().num_of_available_nodes() == 0 {
            return;
        }

        let multibind_nodes: Vec<_> =
            self.bind_node_set.borrow().current_multibind_nodes().into_values().collect();
        for node_weak in multibind_nodes {
            let request = BindRequest {
                node_moniker: node_weak.upgrade().unwrap().make_component_moniker(),
                node: node_weak.clone(),
                driver_url_suffix: "".to_string(),
                tracker: tracker.clone(),
                composite_only: true,
            };
            self.bind_internal(request).await;
        }

        let orphaned_nodes: Vec<_> =
            self.bind_node_set.borrow().current_orphaned_nodes().into_values().collect();
        for node_weak in orphaned_nodes {
            let request = BindRequest {
                node_moniker: node_weak.upgrade().unwrap().make_component_moniker(),
                node: node_weak.clone(),
                driver_url_suffix: "".to_string(),
                tracker: tracker.clone(),
                composite_only: false,
            };
            self.bind_internal(request).await;
        }
    }

    pub fn record_inspect(&self, root: &fuchsia_inspect::Node) {
        root.record_child("orphan_nodes", |orphans| {
            let mut i = 0;
            for (moniker, node_weak) in self.bind_node_set.borrow().current_orphaned_nodes() {
                if node_weak.upgrade().is_some() {
                    orphans.record_child(format!("orphan-{}", i), |orphan| {
                        orphan.record_string("moniker", moniker);
                    });
                    i += 1;
                }
            }

            orphans.record_bool("bind_all_ongoing", self.bind_node_set.borrow().is_bind_ongoing());
            orphans.record_uint(
                "pending_bind_requests",
                self.pending_bind_requests.borrow().len() as u64,
            );
            orphans.record_uint(
                "pending_orphan_rebind_callbacks",
                self.pending_orphan_rebind_completers.borrow().len() as u64,
            );
        });
    }

    pub fn process_pending_bind_requests(&self) {
        assert!(self.bind_node_set.borrow().is_bind_ongoing());
        if self.pending_bind_requests.borrow().is_empty()
            && self.pending_orphan_rebind_completers.borrow().is_empty()
            && self.pending_spec_bind_filters.borrow().is_empty()
        {
            self.bind_node_set.borrow_mut().end_bind_process();
            return;
        }

        for request in self.pending_bind_requests.borrow().iter() {
            if let Some(node) = request.node.upgrade() {
                self.bind_node_set
                    .borrow_mut()
                    .remove_orphaned_node(&node.make_component_moniker());
            }
        }

        // Commit newly orphaned/multibind nodes and pending bind removals before filtering.
        self.bind_node_set.borrow_mut().start_next_bind_process();

        let have_bind_all_orphans_request =
            !self.pending_orphan_rebind_completers.borrow().is_empty();
        let filtered_spec_requests = if have_bind_all_orphans_request {
            self.pending_spec_bind_filters.borrow_mut().clear();
            Vec::new()
        } else if !self.pending_spec_bind_filters.borrow().is_empty() {
            let filters = std::mem::take(&mut *self.pending_spec_bind_filters.borrow_mut());
            let requests = self.collect_matching_available_requests(&filters);
            if self.pending_bind_requests.borrow().is_empty() && requests.is_empty() {
                self.bind_node_set.borrow_mut().end_bind_process();
                return;
            }
            requests
        } else {
            Vec::new()
        };

        let bind_tracker_size = if have_bind_all_orphans_request {
            self.pending_bind_requests.borrow().len()
                + self.bind_node_set.borrow().num_of_available_nodes()
        } else {
            self.pending_bind_requests.borrow().len() + filtered_spec_requests.len()
        };

        if have_bind_all_orphans_request && bind_tracker_size == 0 {
            for sender in std::mem::take(&mut *self.pending_orphan_rebind_completers.borrow_mut()) {
                let _ = sender.send(vec![]);
            }
            self.bind_node_set.borrow_mut().end_bind_process();
            return;
        }

        let (tx, rx) = oneshot::channel::<Vec<fdd::NodeBindingInfo>>();
        let weak_self = self.weak_self.clone();
        let completers = std::mem::take(&mut *self.pending_orphan_rebind_completers.borrow_mut());
        self.scope.spawn_local(async move {
            let results = rx.await.unwrap_or_default();
            for completer in completers {
                let _ = completer.send(results.clone());
            }
            if let Some(this) = weak_self.upgrade() {
                this.process_pending_bind_requests();
            }
        });

        let tracker = Rc::new(RefCell::new(BindResultTracker::new(bind_tracker_size, tx)));

        let pending_bind = std::mem::take(&mut *self.pending_bind_requests.borrow_mut());
        let weak_self = self.weak_self.clone();
        self.scope.spawn_local(async move {
            if let Some(this) = weak_self.upgrade() {
                for request in pending_bind {
                    this.bind_internal(request).await;
                    tracker.borrow_mut().report_no_bind();
                }

                for (node_moniker, node, composite_only) in filtered_spec_requests {
                    let request = BindRequest {
                        node_moniker,
                        node,
                        driver_url_suffix: String::new(),
                        tracker: tracker.clone(),
                        composite_only,
                    };
                    this.bind_internal(request).await;
                }

                if have_bind_all_orphans_request {
                    this.try_bind_all_available_internal(tracker).await;
                }
            }
        });
    }
}

impl BindManagerHandle {
    pub fn new(bridge: Box<dyn BindManagerBridge>) -> Self {
        Self(BindManager::new(bridge))
    }

    pub fn has_ongoing_bind(&self) -> bool {
        self.0.bind_node_set.borrow().is_bind_ongoing()
    }

    pub fn bind(
        &self,
        node: &Rc<Node>,
        driver_url_suffix: &str,
        tracker: Rc<RefCell<BindResultTracker>>,
    ) {
        self.0.bind(node, driver_url_suffix, tracker);
    }

    pub async fn try_bind_all_available(&self) -> Vec<fdd::NodeBindingInfo> {
        self.0.try_bind_all_available().await
    }

    pub async fn try_bind_for_parent_specs(&self, parent_specs: &[fdf::ParentSpec2]) {
        self.0.try_bind_for_parent_specs(parent_specs).await;
    }

    pub fn record_inspect(&self, root: &fuchsia_inspect::Node) {
        self.0.record_inspect(root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver_manager_driver_host::DriverHost;
    use driver_manager_node::{MemoryAttributor, NodeManager};
    use driver_manager_utils::DictionaryUtil;
    use fidl::endpoints::DiscoverableProtocolMarker;
    use std::collections::{HashMap, HashSet, VecDeque};

    struct MockNodeManager;

    #[async_trait(?Send)]
    impl NodeManager for MockNodeManager {
        fn clone_box(&self) -> Box<dyn NodeManager> {
            Box::new(MockNodeManager)
        }
        fn bind(&self, _node: &Rc<Node>, _tracker: Rc<RefCell<BindResultTracker>>) {}
        fn bind_to_url(
            &self,
            _node: &Rc<Node>,
            _url: &str,
            _tracker: Rc<RefCell<BindResultTracker>>,
        ) {
        }
        async fn create_driver_host(
            &self,
            _use_next_vdso: bool,
            _driver_host_name_for_colocation: String,
        ) -> Result<Rc<dyn DriverHost>, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }
        async fn create_driver_host_dynamic_linker(
            &self,
            _driver_host_name_for_colocation: String,
        ) -> Result<Rc<dyn DriverHost>, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }
        fn is_test_shutdown_delay_enabled(&self) -> bool {
            false
        }
        fn get_shutdown_test_rng(&self) -> Weak<RefCell<rand::rngs::StdRng>> {
            Weak::new()
        }
        async fn wait_for_bootup(&self) {}
        fn get_dictionary_util(&self) -> Result<Rc<DictionaryUtil>, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }
        fn memory_attributor(&self) -> Option<Rc<dyn MemoryAttributor>> {
            None
        }
    }

    type MatchGate = (oneshot::Sender<()>, oneshot::Receiver<()>);

    #[derive(Default)]
    struct TestBindState {
        state_changed_tx: Option<mpsc::UnboundedSender<()>>,
        matching_nodes: HashSet<String>,
        seen_filter_lens: Vec<usize>,
        match_calls: Vec<String>,
        start_driver_calls: Vec<String>,
        bind_spec_calls: Vec<(String, bool)>,
        match_responses: HashMap<String, VecDeque<fidl::Result<fdi::MatchDriverResult>>>,
        parent_spec_matches: HashMap<String, VecDeque<Vec<fdf::CompositeParent>>>,
        match_gates: HashMap<String, MatchGate>,
    }

    struct MockBindManagerBridge {
        state: Rc<RefCell<TestBindState>>,
    }

    #[async_trait(?Send)]
    impl BindManagerBridge for MockBindManagerBridge {
        fn box_clone(&self) -> Box<dyn BindManagerBridge> {
            Box::new(Self { state: self.state.clone() })
        }

        fn on_binding_state_changed(&self) {
            if let Some(tx) = &self.state.borrow().state_changed_tx {
                let _ = tx.unbounded_send(());
            }
        }

        fn match_parent_specs(&self, node: &Rc<Node>) -> Vec<fdf::CompositeParent> {
            self.state
                .borrow_mut()
                .parent_spec_matches
                .get_mut(node.name())
                .and_then(|queue| queue.pop_front())
                .unwrap_or_default()
        }

        fn node_matches_any_parent_spec(
            &self,
            node: &Rc<Node>,
            parent_specs: &[fdf::ParentSpec2],
        ) -> bool {
            let mut state = self.state.borrow_mut();
            state.seen_filter_lens.push(parent_specs.len());
            state.matching_nodes.contains(node.name())
        }

        async fn request_match_from_driver_index(
            &self,
            args: fdi::MatchDriverArgs,
        ) -> fidl::Result<fdi::MatchDriverResult> {
            let name = args.name.unwrap_or_default();
            let gate = {
                let mut state = self.state.borrow_mut();
                state.match_calls.push(name.clone());
                state.match_gates.remove(&name)
            };
            if let Some((entered_tx, proceed_rx)) = gate {
                let _ = entered_tx.send(());
                let _ = proceed_rx.await;
            }
            let mut state = self.state.borrow_mut();
            state
                .match_responses
                .get_mut(&name)
                .and_then(|queue| queue.pop_front())
                .unwrap_or_else(not_found_err)
        }

        async fn start_driver(
            &self,
            node: &Rc<Node>,
            driver_info: fdf::DriverInfo,
        ) -> Result<String, zx::Status> {
            self.state.borrow_mut().start_driver_calls.push(node.name().to_string());
            Ok(driver_info.url.unwrap_or_else(|| "driver://started".to_string()))
        }

        fn bind_to_parent_spec(
            &self,
            parents: &[fdf::CompositeParent],
            node: Weak<Node>,
            enable_multibind: bool,
        ) -> Result<BindSpecResult, zx::Status> {
            let node_name =
                node.upgrade().map(|n| n.name().to_string()).unwrap_or_else(|| "<freed>".into());
            self.state.borrow_mut().bind_spec_calls.push((node_name, enable_multibind));
            Ok(BindSpecResult {
                bound_composite_parents: parents.to_vec(),
                completed_node_and_drivers: vec![],
            })
        }
    }

    fn not_found_err() -> fidl::Result<fdi::MatchDriverResult> {
        Err(fidl::Error::ClientChannelClosed {
            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::NOT_FOUND)),
            protocol_name: fdi::DriverIndexMarker::PROTOCOL_NAME,
        })
    }

    fn driver_match(url: &str) -> fidl::Result<fdi::MatchDriverResult> {
        Ok(fdi::MatchDriverResult::Driver(fdf::DriverInfo {
            url: Some(url.to_string()),
            ..Default::default()
        }))
    }

    fn composite_parent(spec_name: &str) -> fdf::CompositeParent {
        fdf::CompositeParent {
            composite: Some(fdf::CompositeInfo {
                spec: Some(fdf::CompositeNodeSpec {
                    name: Some(spec_name.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            index: Some(0),
            ..Default::default()
        }
    }

    fn sample_parent_spec(key: &str, val: u32) -> fdf::ParentSpec2 {
        fdf::ParentSpec2 {
            bind_rules: vec![fdf::BindRule2 {
                key: key.to_string(),
                condition: fdf::Condition::Accept,
                values: vec![fdf::NodePropertyValue::IntValue(val)],
            }],
            properties: vec![],
        }
    }

    fn create_test_bind_manager()
    -> (BindManagerHandle, Rc<RefCell<TestBindState>>, mpsc::UnboundedReceiver<()>) {
        let (state_tx, state_rx) = mpsc::unbounded();
        let state = Rc::new(RefCell::new(TestBindState {
            state_changed_tx: Some(state_tx),
            ..Default::default()
        }));
        let bridge = Box::new(MockBindManagerBridge { state: state.clone() });
        (BindManagerHandle::new(bridge), state, state_rx)
    }

    fn new_node(name: &str) -> Rc<Node> {
        Node::new(name, Weak::new(), Box::new(MockNodeManager))
    }

    async fn wait_until_idle(
        handle: &BindManagerHandle,
        state_rx: &mut mpsc::UnboundedReceiver<()>,
    ) {
        while handle.has_ongoing_bind() {
            state_rx.next().await.expect("bind state channel closed");
        }
    }

    fn start_tracked_bind(
        handle: &BindManagerHandle,
        node: &Rc<Node>,
    ) -> oneshot::Receiver<Vec<fdd::NodeBindingInfo>> {
        let (tx, rx) = oneshot::channel();
        let tracker = Rc::new(RefCell::new(BindResultTracker::new(1, tx)));
        handle.bind(node, "", tracker);
        rx
    }

    #[fuchsia::test]
    async fn test_try_bind_for_parent_specs_filters_available_nodes() {
        let (handle, state, mut state_rx) = create_test_bind_manager();

        let orphan_match = new_node("orphan_match");
        let orphan_no_match = new_node("orphan_no_match");
        let orphan_freed = new_node("orphan_freed");
        let multibind_match = new_node("multibind_match");
        let multibind_no_match = new_node("multibind_no_match");

        // Register orphans and multibind nodes.
        assert!(start_tracked_bind(&handle, &orphan_match).await.unwrap().is_empty());
        wait_until_idle(&handle, &mut state_rx).await;
        assert!(start_tracked_bind(&handle, &orphan_no_match).await.unwrap().is_empty());
        wait_until_idle(&handle, &mut state_rx).await;
        assert!(start_tracked_bind(&handle, &orphan_freed).await.unwrap().is_empty());
        wait_until_idle(&handle, &mut state_rx).await;

        {
            let mut s = state.borrow_mut();
            s.parent_spec_matches
                .entry("multibind_match".into())
                .or_default()
                .push_back(vec![composite_parent("spec_a")]);
            s.parent_spec_matches
                .entry("multibind_no_match".into())
                .or_default()
                .push_back(vec![composite_parent("spec_b")]);
        }
        assert_eq!(start_tracked_bind(&handle, &multibind_match).await.unwrap().len(), 1);
        wait_until_idle(&handle, &mut state_rx).await;
        assert_eq!(start_tracked_bind(&handle, &multibind_no_match).await.unwrap().len(), 1);
        wait_until_idle(&handle, &mut state_rx).await;

        drop(orphan_freed);

        {
            let mut s = state.borrow_mut();
            s.match_calls.clear();
            s.start_driver_calls.clear();
            s.bind_spec_calls.clear();
            s.matching_nodes.insert("orphan_match".into());
            s.matching_nodes.insert("multibind_match".into());
            // Orphan binds regular driver (composite_only = false); multibind binds locally via
            // match_parent_specs without querying DriverIndex.
            s.match_responses
                .entry("orphan_match".into())
                .or_default()
                .push_back(driver_match("driver://orphan_bound"));
            s.parent_spec_matches
                .entry("multibind_match".into())
                .or_default()
                .push_back(vec![composite_parent("spec_new")]);
        }

        // Empty parent_specs is a no-op.
        handle.try_bind_for_parent_specs(&[]).await;
        assert!(state.borrow().match_calls.is_empty());

        handle.try_bind_for_parent_specs(&[sample_parent_spec("k", 1)]).await;
        wait_until_idle(&handle, &mut state_rx).await;

        let s = state.borrow();
        let match_set: HashSet<&str> = s.match_calls.iter().map(String::as_str).collect();
        assert_eq!(match_set, HashSet::from(["orphan_match"]));
        assert_eq!(s.start_driver_calls, vec!["orphan_match".to_string()]);
        assert_eq!(s.bind_spec_calls, vec![("multibind_match".to_string(), true)]);
    }

    #[fuchsia::test]
    async fn test_pending_spec_bind_filters_post_wave_orphans_and_skips_pending_bind() {
        let (handle, state, mut state_rx) = create_test_bind_manager();

        let node_pending = new_node("node_pending");
        let orphan_nomatch = new_node("orphan_nomatch");
        assert!(start_tracked_bind(&handle, &node_pending).await.unwrap().is_empty());
        wait_until_idle(&handle, &mut state_rx).await;
        assert!(start_tracked_bind(&handle, &orphan_nomatch).await.unwrap().is_empty());
        wait_until_idle(&handle, &mut state_rx).await;

        // Gate wave 1 on node_ongoing so it stays ongoing while requests queue.
        let (entered_tx, entered_rx) = oneshot::channel();
        let (proceed_tx, proceed_rx) = oneshot::channel();
        let node_ongoing = new_node("node_ongoing");
        {
            let mut s = state.borrow_mut();
            s.match_calls.clear();
            s.start_driver_calls.clear();
            s.match_gates.insert("node_ongoing".into(), (entered_tx, proceed_rx));
            // Wave 1 returns NOT_FOUND so node_ongoing becomes a post-wave orphan;
            // wave 2 matches node_ongoing via the queued spec filter.
            let q = s.match_responses.entry("node_ongoing".into()).or_default();
            q.push_back(not_found_err());
            q.push_back(driver_match("driver://ongoing_spec"));
            s.match_responses
                .entry("node_pending".into())
                .or_default()
                .push_back(driver_match("driver://pending"));
        }

        let rx_ongoing = start_tracked_bind(&handle, &node_ongoing);
        assert!(handle.has_ongoing_bind());
        entered_rx.await.unwrap();

        {
            let mut s = state.borrow_mut();
            s.match_calls.clear();
            s.matching_nodes.insert("node_ongoing".into());
            s.matching_nodes.insert("node_pending".into());
        }

        // Enqueue a bind for pre-existing orphan node_pending and two spec filter requests.
        let rx_pending = start_tracked_bind(&handle, &node_pending);
        handle.try_bind_for_parent_specs(&[sample_parent_spec("k", 1)]).await;
        handle.try_bind_for_parent_specs(&[sample_parent_spec("k", 2)]).await;
        assert_eq!(handle.0.pending_spec_bind_filters.borrow().len(), 2);

        let _ = proceed_tx.send(());

        assert!(rx_ongoing.await.unwrap().is_empty());
        let pending_results = rx_pending.await.unwrap();
        wait_until_idle(&handle, &mut state_rx).await;

        assert_eq!(pending_results.len(), 1);
        assert_eq!(pending_results[0].node_name.as_deref(), Some("node_pending"));
        assert_eq!(pending_results[0].driver_url.as_deref(), Some("driver://pending"));

        let s = state.borrow();
        // Post-wave orphan node_ongoing matched once in wave 2; node_pending matched only once
        // (not re-queued by filtered_spec_requests).
        assert_eq!(s.match_calls.iter().filter(|n| *n == "node_ongoing").count(), 1);
        assert_eq!(s.match_calls.iter().filter(|n| *n == "node_pending").count(), 1);
        assert!(!s.match_calls.iter().any(|n| n == "orphan_nomatch"));
        assert!(s.seen_filter_lens.iter().all(|&len| len == 2));
    }

    #[fuchsia::test]
    async fn test_pending_spec_bind_filters_cleared_by_try_bind_all_and_preserves_results() {
        let (handle, state, mut state_rx) = create_test_bind_manager();

        let orphan1 = new_node("orphan1");
        assert!(start_tracked_bind(&handle, &orphan1).await.unwrap().is_empty());
        wait_until_idle(&handle, &mut state_rx).await;

        let (entered_tx, entered_rx) = oneshot::channel();
        let (proceed_tx, proceed_rx) = oneshot::channel();
        let node_ongoing = new_node("node_ongoing");
        let node_pending = new_node("node_pending");
        {
            let mut s = state.borrow_mut();
            s.match_gates.insert("node_ongoing".into(), (entered_tx, proceed_rx));
            s.match_responses
                .entry("node_ongoing".into())
                .or_default()
                .push_back(driver_match("driver://ongoing"));
            s.match_responses
                .entry("node_pending".into())
                .or_default()
                .push_back(driver_match("driver://pending"));
            s.match_responses
                .entry("orphan1".into())
                .or_default()
                .push_back(driver_match("driver://orphan"));
        }

        let rx_ongoing = start_tracked_bind(&handle, &node_ongoing);
        entered_rx.await.unwrap();

        state.borrow_mut().matching_nodes.insert("orphan1".into());
        let rx_pending = start_tracked_bind(&handle, &node_pending);
        handle.try_bind_for_parent_specs(&[sample_parent_spec("k", 1)]).await;
        assert_eq!(handle.0.pending_spec_bind_filters.borrow().len(), 1);

        let mut bind_all_fut = std::pin::pin!(handle.try_bind_all_available());
        assert!(futures::poll!(bind_all_fut.as_mut()).is_pending());

        state.borrow_mut().match_calls.clear();
        state.borrow_mut().seen_filter_lens.clear();
        let _ = proceed_tx.send(());

        assert_eq!(rx_ongoing.await.unwrap().len(), 1);
        let pending_results = rx_pending.await.unwrap();
        let bind_all_results = bind_all_fut.await;
        wait_until_idle(&handle, &mut state_rx).await;

        assert!(handle.0.pending_spec_bind_filters.borrow().is_empty());
        assert!(state.borrow().seen_filter_lens.is_empty());

        assert_eq!(pending_results.len(), 1);
        assert_eq!(pending_results[0].node_name.as_deref(), Some("node_pending"));
        assert_eq!(pending_results[0].driver_url.as_deref(), Some("driver://pending"));

        assert_eq!(bind_all_results.len(), 1);
        assert_eq!(bind_all_results[0].node_name.as_deref(), Some("orphan1"));
        assert_eq!(bind_all_results[0].driver_url.as_deref(), Some("driver://orphan"));
    }

    #[fuchsia::test]
    async fn test_pending_spec_bind_filters_no_matches_ends_bind_process() {
        let (handle, state, mut state_rx) = create_test_bind_manager();

        let (entered_tx, entered_rx) = oneshot::channel();
        let (proceed_tx, proceed_rx) = oneshot::channel();
        let node_ongoing = new_node("node_ongoing");
        {
            let mut s = state.borrow_mut();
            s.match_gates.insert("node_ongoing".into(), (entered_tx, proceed_rx));
            s.match_responses
                .entry("node_ongoing".into())
                .or_default()
                .push_back(driver_match("driver://ongoing"));
        }

        let rx_ongoing = start_tracked_bind(&handle, &node_ongoing);
        entered_rx.await.unwrap();

        handle.try_bind_for_parent_specs(&[sample_parent_spec("k", 1)]).await;
        assert_eq!(handle.0.pending_spec_bind_filters.borrow().len(), 1);

        let _ = proceed_tx.send(());
        assert_eq!(rx_ongoing.await.unwrap().len(), 1);
        wait_until_idle(&handle, &mut state_rx).await;
        assert!(!handle.has_ongoing_bind());
        assert!(handle.0.pending_spec_bind_filters.borrow().is_empty());
    }
}
