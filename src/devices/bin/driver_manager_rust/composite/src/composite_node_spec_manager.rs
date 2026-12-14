// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{CompositeManagerBridge, CompositeNodeSpec};
use driver_manager_bind::{BindSpecResult, CompositeNodeAndDriver};
use driver_manager_node::{Node, NodeManager};
use fidl_fuchsia_driver_development as fdd;
use fidl_fuchsia_driver_framework as fdf;
use futures::channel::oneshot;
use log::{error, info, warn};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Weak;

fn is_spec_name_valid(name: &str) -> bool {
    name.as_bytes()
        .iter()
        .all(|&b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_'))
}

fn is_valid_property_value(val: &fdf::NodePropertyValue) -> bool {
    matches!(
        val,
        fdf::NodePropertyValue::IntValue(_)
            | fdf::NodePropertyValue::StringValue(_)
            | fdf::NodePropertyValue::BoolValue(_)
            | fdf::NodePropertyValue::EnumValue(_)
    )
}

fn validate_parent_bind_rules(parents: &[fdf::ParentSpec2]) -> bool {
    for parent in parents {
        if parent.bind_rules.is_empty() {
            return false;
        }
        let mut keys = HashSet::with_capacity(parent.bind_rules.len());
        for rule in &parent.bind_rules {
            if !keys.insert(rule.key.as_str()) {
                return false;
            }
            if !matches!(rule.condition, fdf::Condition::Accept | fdf::Condition::Reject) {
                return false;
            }
            let Some(first_val) = rule.values.first() else {
                return false;
            };
            if !is_valid_property_value(first_val) {
                return false;
            }
            if rule
                .values
                .iter()
                .any(|val| std::mem::discriminant(val) != std::mem::discriminant(first_val))
            {
                return false;
            }
        }
    }
    true
}

struct RebindSpecGuard<'a> {
    rebinding_spec_counts: &'a RefCell<HashMap<String, usize>>,
    spec_name: String,
}

impl<'a> RebindSpecGuard<'a> {
    fn new(rebinding_spec_counts: &'a RefCell<HashMap<String, usize>>, spec_name: String) -> Self {
        *rebinding_spec_counts.borrow_mut().entry(spec_name.clone()).or_insert(0) += 1;
        Self { rebinding_spec_counts, spec_name }
    }
}

impl Drop for RebindSpecGuard<'_> {
    fn drop(&mut self) {
        let mut counts = self.rebinding_spec_counts.borrow_mut();
        if let Some(count) = counts.get_mut(&self.spec_name) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.spec_name);
            }
        }
    }
}

pub struct CompositeNodeSpecManager {
    bridge: Box<dyn CompositeManagerBridge>,
    specs: RefCell<HashMap<String, CompositeNodeSpec>>,
    // Tracks specs currently undergoing Rebind (match_composite_node_spec through remove
    // completion) so match_unmatched_specs / rebind_composites_with_driver do not re-match them
    // while CompositeNodeSpec::remove has temporarily cleared matched_driver.
    rebinding_spec_counts: RefCell<HashMap<String, usize>>,
}

impl CompositeNodeSpecManager {
    pub fn new(bridge: Box<dyn CompositeManagerBridge>) -> Self {
        Self {
            bridge,
            specs: RefCell::new(HashMap::new()),
            rebinding_spec_counts: RefCell::new(HashMap::new()),
        }
    }

    fn is_spec_rebinding(&self, spec_name: &str) -> bool {
        self.rebinding_spec_counts.borrow().contains_key(spec_name)
    }

    fn check_existing_spec(
        &self,
        spec: &CompositeNodeSpec,
    ) -> Option<Result<(), fdf::CompositeNodeSpecError>> {
        let name = spec.name();
        let specs = self.specs.borrow();
        let existing = specs.get(name)?;
        if existing.has_same_definition(spec) {
            info!("Composite node spec '{}' already exists with the same definition", name);
            return Some(Ok(()));
        }
        error!("Duplicate composite node spec {} with different definition", name);
        Some(Err(fdf::CompositeNodeSpecError::AlreadyExists))
    }

    pub async fn add_spec(
        &self,
        fidl_spec: fdf::CompositeNodeSpec,
        node_manager: Box<dyn NodeManager>,
    ) -> Result<(), fdf::CompositeNodeSpecError> {
        let Some(name) = fidl_spec.name.filter(|n| !n.is_empty()) else {
            return Err(fdf::CompositeNodeSpecError::MissingArgs);
        };
        let Some(parents) = fidl_spec.parents2 else {
            return Err(fdf::CompositeNodeSpecError::MissingArgs);
        };
        if parents.is_empty() {
            return Err(fdf::CompositeNodeSpecError::EmptyNodes);
        }

        let driver_host_name_for_colocation = fidl_spec.driver_host.unwrap_or_default();
        let mut spec = CompositeNodeSpec::new(
            name.clone(),
            parents.clone(),
            node_manager,
            driver_host_name_for_colocation,
        );
        if let Some(result) = self.check_existing_spec(&spec) {
            return result;
        }

        if !is_spec_name_valid(&name) || !validate_parent_bind_rules(&parents) {
            warn!("Composite node spec {} has invalid name or bind rules", name);
            return Err(fdf::CompositeNodeSpecError::DriverIndexFailure);
        }

        let parent_properties = spec.parent_properties_fidl();
        let match_result =
            self.bridge.match_composite_node_spec(&name, &parent_properties, None).await;
        if matches!(match_result, Ok(_) | Err(zx::Status::ALREADY_EXISTS))
            && let Some(result) = self.check_existing_spec(&spec)
        {
            return result;
        }
        let matched_driver = match match_result {
            Ok(matched_driver) => matched_driver,
            Err(e) => {
                error!("Failed to match composite node spec with driver index: {}", e);
                return Err(fdf::CompositeNodeSpecError::DriverIndexFailure);
            }
        };

        let is_matched = matched_driver.is_some();
        spec.set_matched_driver(matched_driver);
        self.specs.borrow_mut().insert(name, spec);

        if is_matched {
            self.bridge.bind_nodes_for_parent_specs(&parents).await;
        }
        Ok(())
    }

    pub fn bind_parent_spec(
        &self,
        composite_parents: &[fdf::CompositeParent],
        node_ptr: Weak<Node>,
        enable_multibind: bool,
    ) -> Result<BindSpecResult, zx::Status> {
        if composite_parents.is_empty() {
            error!("composite_parents needs to contain at least one composite parent.");
            return Err(zx::Status::INVALID_ARGS);
        }

        let mut bound_composite_parents = Vec::new();
        let mut node_and_drivers = Vec::new();

        for composite_parent in composite_parents {
            let composite = match &composite_parent.composite {
                Some(c) => c,
                None => {
                    warn!("CompositeParent missing composite.");
                    continue;
                }
            };

            let index = match composite_parent.index {
                Some(i) => i,
                None => {
                    warn!("CompositeParent missing index.");
                    continue;
                }
            };

            let matched_driver = match &composite.matched_driver {
                Some(md) => md,
                None => continue,
            };

            if matched_driver.composite_driver.is_none() || matched_driver.parent_names.is_none() {
                warn!("CompositeDriverMatch does not have all needed fields.");
                continue;
            }

            let spec_info = match &composite.spec {
                Some(s) => s,
                None => {
                    warn!("CompositeInfo missing spec.");
                    continue;
                }
            };

            let (name, parents) = match (&spec_info.name, &spec_info.parents2) {
                (Some(name), Some(parents)) => (name, parents.len()),
                _ => {
                    warn!("CompositeNodeSpec missing name or parents2.");
                    continue;
                }
            };

            if index as usize >= parents
                || matched_driver.parent_names.as_ref().unwrap().len() != parents
            {
                warn!(
                    "Parent names count does not match the spec parent count or index is out of bounds."
                );
                continue;
            }

            let mut specs = self.specs.borrow_mut();
            let spec = match specs.get_mut(name) {
                Some(s) => s,
                None => {
                    error!("Missing composite node spec {}", name);
                    continue;
                }
            };

            match spec.bind_parent(composite_parent.clone(), node_ptr.clone()) {
                Ok(Some(composite_node)) => {
                    bound_composite_parents.push(composite_parent.clone());
                    if let Some(driver) = &matched_driver.composite_driver {
                        node_and_drivers.push(CompositeNodeAndDriver {
                            driver: driver.clone(),
                            node: composite_node,
                        });
                    }
                }
                Ok(None) => {
                    bound_composite_parents.push(composite_parent.clone());
                }
                Err(zx::Status::ALREADY_BOUND) => {
                    continue;
                }
                Err(e) => {
                    error!("Failed to bind node: {}", e);
                    continue;
                }
            }

            if !enable_multibind {
                break;
            }
        }

        if !bound_composite_parents.is_empty() {
            Ok(BindSpecResult {
                bound_composite_parents,
                completed_node_and_drivers: node_and_drivers,
            })
        } else {
            Err(zx::Status::NOT_FOUND)
        }
    }

    pub fn match_parent_specs(
        &self,
        properties: &[fdf::NodeProperty2],
    ) -> Vec<fdf::CompositeParent> {
        let Some(prop_map) = crate::build_node_property_map(properties) else {
            return Vec::new();
        };
        let specs = self.specs.borrow();
        let mut matched_parents = Vec::new();
        for spec in specs.values() {
            matched_parents.extend(spec.match_parent_specs_with_property_map(&prop_map));
        }
        matched_parents
    }

    pub async fn match_unmatched_specs(&self) {
        let unmatched: Vec<(String, Vec<Vec<fdf::NodeProperty2>>)> = self
            .specs
            .borrow()
            .iter()
            .filter(|(name, spec)| spec.matched_driver().is_none() && !self.is_spec_rebinding(name))
            .map(|(name, spec)| (name.clone(), spec.parent_properties_fidl()))
            .collect();

        for (name, parent_properties) in unmatched {
            match self.bridge.match_composite_node_spec(&name, &parent_properties, None).await {
                Ok(Some(matched_driver)) => {
                    if !self.is_spec_rebinding(&name)
                        && let Some(spec) = self.specs.borrow_mut().get_mut(&name)
                        && spec.matched_driver().is_none()
                    {
                        spec.set_matched_driver(Some(matched_driver));
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    warn!("Failed to match composite node spec '{}': {}", name, e);
                }
            }
        }
    }

    pub async fn rebind(
        &self,
        spec_name: String,
        restart_driver_url_suffix: Option<String>,
    ) -> Result<(), zx::Status> {
        let parent_properties = {
            let specs = self.specs.borrow();
            let Some(spec) = specs.get(&spec_name) else {
                warn!("Spec {} is not available for rebind", spec_name);
                return Err(zx::Status::NOT_FOUND);
            };
            spec.parent_properties_fidl()
        };

        let rebind_guard = RebindSpecGuard::new(&self.rebinding_spec_counts, spec_name.clone());
        let matched_driver = self
            .bridge
            .match_composite_node_spec(
                &spec_name,
                &parent_properties,
                restart_driver_url_suffix.as_deref(),
            )
            .await?;

        self.on_request_rebind_complete(spec_name, matched_driver, rebind_guard).await
    }

    async fn on_request_rebind_complete(
        &self,
        spec_name: String,
        matched_driver: Option<fdf::CompositeDriverMatch>,
        rebind_guard: RebindSpecGuard<'_>,
    ) -> Result<(), zx::Status> {
        let rx = {
            let mut specs = self.specs.borrow_mut();
            let Some(spec) = specs.get_mut(&spec_name) else {
                return Err(zx::Status::NOT_FOUND);
            };

            let (tx, rx) = oneshot::channel();
            spec.remove(tx);
            rx
        };
        rx.await.map_err(|_| zx::Status::INTERNAL)??;
        drop(rebind_guard);

        if let Some(spec) = self.specs.borrow_mut().get_mut(&spec_name) {
            spec.set_matched_driver(matched_driver);
        }

        log::debug!("Rebinding composite node spec {}", spec_name);
        self.bridge.bind_nodes_for_composite_node_spec().await;
        Ok(())
    }

    pub async fn rebind_composites_with_driver(&self, driver_url: &str) -> u32 {
        let candidates: Vec<(String, Vec<Vec<fdf::NodeProperty2>>, bool)> = self
            .specs
            .borrow()
            .iter()
            .filter_map(|(name, spec)| {
                let was_target = spec.matched_driver_url() == Some(driver_url);
                if was_target || (spec.matched_driver().is_none() && !self.is_spec_rebinding(name))
                {
                    Some((name.clone(), spec.parent_properties_fidl(), was_target))
                } else {
                    None
                }
            })
            .collect();

        let mut count = 0u32;
        let mut needs_bind = false;
        for (name, parent_properties, was_target) in candidates {
            if !was_target && self.is_spec_rebinding(&name) {
                continue;
            }
            let rebind_guard =
                was_target.then(|| RebindSpecGuard::new(&self.rebinding_spec_counts, name.clone()));
            let Ok(matched_driver) =
                self.bridge.match_composite_node_spec(&name, &parent_properties, None).await
            else {
                continue;
            };

            if !was_target && matched_driver.is_none() {
                continue;
            }

            if was_target {
                let rx = {
                    let mut specs = self.specs.borrow_mut();
                    let Some(spec) = specs.get_mut(&name) else {
                        continue;
                    };
                    let (tx, rx) = oneshot::channel();
                    spec.remove(tx);
                    rx
                };
                if !matches!(rx.await, Ok(Ok(()))) {
                    continue;
                }
            }
            drop(rebind_guard);

            if !was_target && self.is_spec_rebinding(&name) {
                continue;
            }
            let mut specs = self.specs.borrow_mut();
            let Some(spec) = specs.get_mut(&name) else {
                continue;
            };
            if !was_target && spec.matched_driver().is_some() {
                continue;
            }
            spec.set_matched_driver(matched_driver);
            if was_target || spec.matched_driver_url() == Some(driver_url) {
                count += 1;
            }
            needs_bind = true;
        }

        if needs_bind {
            self.bridge.bind_nodes_for_composite_node_spec().await;
        }
        count
    }

    pub fn get_composite_info(&self) -> Vec<fdd::CompositeNodeInfo> {
        self.specs.borrow().values().map(|spec| spec.get_composite_info()).collect()
    }

    pub fn get_composite_specs_info(&self, name_filter: Option<&str>) -> Vec<fdf::CompositeInfo> {
        let specs = self.specs.borrow();
        match name_filter.filter(|s| !s.is_empty()) {
            Some(name) => {
                specs.get(name).map(|s| s.get_composite_spec_info()).into_iter().collect()
            }
            None => specs.values().map(|s| s.get_composite_spec_info()).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use driver_manager_driver_host::DriverHost;
    use driver_manager_node::{MemoryAttributor, NodeManager};
    use driver_manager_types::BindResultTracker;
    use driver_manager_utils::DictionaryUtil;
    use rand::rngs::StdRng;
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    const TEST_SPEC_NAME: &str = "test_spec";
    const TEST_BIND_KEY: &str = "fuchsia.BIND_PROTOCOL";
    const TEST_BIND_VALUE: u32 = 1;
    const TEST_PROPERTY_KEY: &str = "fuchsia.test.PROPERTY";
    const TEST_PROPERTY_VALUE: u32 = 10;

    type MatchSpecResultReceiver =
        oneshot::Receiver<Result<Option<fdf::CompositeDriverMatch>, zx::Status>>;

    #[derive(Clone, Default)]
    struct FakeBridge {
        match_calls: Rc<Cell<usize>>,
        matched_driver: Rc<RefCell<Option<fdf::CompositeDriverMatch>>>,
        pending_match_results: Rc<RefCell<VecDeque<MatchSpecResultReceiver>>>,
    }

    impl FakeBridge {
        fn match_calls(&self) -> usize {
            self.match_calls.get()
        }

        fn set_matched_driver(&self, matched_driver: Option<fdf::CompositeDriverMatch>) {
            *self.matched_driver.borrow_mut() = matched_driver;
        }

        fn enqueue_match_result(
            &self,
        ) -> oneshot::Sender<Result<Option<fdf::CompositeDriverMatch>, zx::Status>> {
            let (sender, receiver) = oneshot::channel();
            self.pending_match_results.borrow_mut().push_back(receiver);
            sender
        }
    }

    #[async_trait(?Send)]
    impl CompositeManagerBridge for FakeBridge {
        fn box_clone(&self) -> Box<dyn CompositeManagerBridge> {
            Box::new(self.clone())
        }

        async fn bind_nodes_for_composite_node_spec(&self) {}

        async fn bind_nodes_for_parent_specs(&self, _parent_specs: &[fdf::ParentSpec2]) {}

        async fn match_composite_node_spec(
            &self,
            _name: &str,
            _parent_properties: &[Vec<fdf::NodeProperty2>],
            _driver_url_suffix: Option<&str>,
        ) -> Result<Option<fdf::CompositeDriverMatch>, zx::Status> {
            self.match_calls.set(self.match_calls.get() + 1);
            let receiver = self.pending_match_results.borrow_mut().pop_front();
            match receiver {
                Some(receiver) => receiver.await.unwrap(),
                None => Ok(self.matched_driver.borrow().clone()),
            }
        }
    }

    struct FakeNodeManager;

    #[async_trait(?Send)]
    impl NodeManager for FakeNodeManager {
        fn clone_box(&self) -> Box<dyn NodeManager> {
            Box::new(Self)
        }

        fn bind(&self, _node: &Rc<Node>, _tracker: Rc<RefCell<BindResultTracker>>) {}

        fn bind_to_url(
            &self,
            _node: &Rc<Node>,
            _driver_url_suffix: &str,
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

        fn get_shutdown_test_rng(&self) -> Weak<RefCell<StdRng>> {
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

    fn make_default_parent_spec() -> fdf::ParentSpec2 {
        fdf::ParentSpec2 {
            bind_rules: vec![fdf::BindRule2 {
                key: TEST_BIND_KEY.to_string(),
                condition: fdf::Condition::Accept,
                values: vec![fdf::NodePropertyValue::IntValue(TEST_BIND_VALUE)],
            }],
            properties: vec![fdf::NodeProperty2 {
                key: TEST_PROPERTY_KEY.to_string(),
                value: fdf::NodePropertyValue::IntValue(TEST_PROPERTY_VALUE),
            }],
        }
    }

    fn make_modified_parent_spec(mutate: impl FnOnce(&mut fdf::ParentSpec2)) -> fdf::ParentSpec2 {
        let mut parent = make_default_parent_spec();
        mutate(&mut parent);
        parent
    }

    fn make_fidl_spec(
        name: &str,
        parents: Vec<fdf::ParentSpec2>,
        driver_host: Option<&str>,
    ) -> fdf::CompositeNodeSpec {
        fdf::CompositeNodeSpec {
            name: Some(name.to_string()),
            parents2: Some(parents),
            driver_host: driver_host.map(str::to_string),
            ..Default::default()
        }
    }

    #[fuchsia::test]
    async fn test_add_duplicate_identical_spec_succeeds() {
        let bridge = FakeBridge::default();
        let manager = CompositeNodeSpecManager::new(Box::new(bridge.clone()));

        let fidl_spec = make_fidl_spec(TEST_SPEC_NAME, vec![make_default_parent_spec()], None);
        assert_eq!(manager.add_spec(fidl_spec, Box::new(FakeNodeManager)).await, Ok(()));
        assert_eq!(bridge.match_calls(), 1);

        let duplicate_fidl_spec =
            make_fidl_spec(TEST_SPEC_NAME, vec![make_default_parent_spec()], None);
        assert_eq!(manager.add_spec(duplicate_fidl_spec, Box::new(FakeNodeManager)).await, Ok(()));
        assert_eq!(bridge.match_calls(), 1);

        // Verify the same idempotent behavior when a non-empty driver_host is set.
        const COLOCATED_SPEC_NAME: &str = "colocated_spec";
        let fidl_spec =
            make_fidl_spec(COLOCATED_SPEC_NAME, vec![make_default_parent_spec()], Some("host-a"));
        assert_eq!(manager.add_spec(fidl_spec, Box::new(FakeNodeManager)).await, Ok(()));
        assert_eq!(bridge.match_calls(), 2);

        let duplicate_fidl_spec =
            make_fidl_spec(COLOCATED_SPEC_NAME, vec![make_default_parent_spec()], Some("host-a"));
        assert_eq!(manager.add_spec(duplicate_fidl_spec, Box::new(FakeNodeManager)).await, Ok(()));
        assert_eq!(bridge.match_calls(), 2);
    }

    #[fuchsia::test]
    async fn test_add_duplicate_different_spec_returns_already_exists() {
        let bridge = FakeBridge::default();
        let manager = CompositeNodeSpecManager::new(Box::new(bridge.clone()));

        let fidl_spec = make_fidl_spec(TEST_SPEC_NAME, vec![make_default_parent_spec()], None);
        assert_eq!(manager.add_spec(fidl_spec, Box::new(FakeNodeManager)).await, Ok(()));
        assert_eq!(bridge.match_calls(), 1);

        let different_specs = [
            // Different parent count.
            (vec![make_default_parent_spec(), make_default_parent_spec()], None),
            // Different bind rule key.
            (
                vec![make_modified_parent_spec(|parent| {
                    parent.bind_rules[0].key = "fuchsia.OTHER_KEY".to_string();
                })],
                None,
            ),
            // Different bind rule condition.
            (
                vec![make_modified_parent_spec(|parent| {
                    parent.bind_rules[0].condition = fdf::Condition::Reject;
                })],
                None,
            ),
            // Different bind rule value.
            (
                vec![make_modified_parent_spec(|parent| {
                    parent.bind_rules[0].values =
                        vec![fdf::NodePropertyValue::IntValue(TEST_BIND_VALUE + 1)];
                })],
                None,
            ),
            // Different property key.
            (
                vec![make_modified_parent_spec(|parent| {
                    parent.properties[0].key = "fuchsia.test.OTHER_PROPERTY".to_string();
                })],
                None,
            ),
            // Different property value.
            (
                vec![make_modified_parent_spec(|parent| {
                    parent.properties[0].value =
                        fdf::NodePropertyValue::IntValue(TEST_PROPERTY_VALUE + 1);
                })],
                None,
            ),
            // Different driver_host (empty vs non-empty).
            (vec![make_default_parent_spec()], Some("host-a")),
        ];

        for (parents, driver_host) in different_specs {
            let duplicate_fidl_spec = make_fidl_spec(TEST_SPEC_NAME, parents, driver_host);
            assert_eq!(
                manager.add_spec(duplicate_fidl_spec, Box::new(FakeNodeManager)).await,
                Err(fdf::CompositeNodeSpecError::AlreadyExists)
            );
            assert_eq!(bridge.match_calls(), 1);
        }

        // For a spec with a non-empty driver_host, re-adding with empty or a different host fails.
        const COLOCATED_SPEC_NAME: &str = "colocated_spec";
        let fidl_spec =
            make_fidl_spec(COLOCATED_SPEC_NAME, vec![make_default_parent_spec()], Some("host-a"));
        assert_eq!(manager.add_spec(fidl_spec, Box::new(FakeNodeManager)).await, Ok(()));
        assert_eq!(bridge.match_calls(), 2);

        for driver_host in [None, Some(""), Some("host-b")] {
            let duplicate_fidl_spec =
                make_fidl_spec(COLOCATED_SPEC_NAME, vec![make_default_parent_spec()], driver_host);
            assert_eq!(
                manager.add_spec(duplicate_fidl_spec, Box::new(FakeNodeManager)).await,
                Err(fdf::CompositeNodeSpecError::AlreadyExists)
            );
            assert_eq!(bridge.match_calls(), 2);
        }
    }

    #[fuchsia::test]
    async fn test_overlapping_add_spec() {
        let bridge = FakeBridge::default();
        let manager = CompositeNodeSpecManager::new(Box::new(bridge.clone()));

        let run_overlapping = async |name: &str, second_parents: Vec<fdf::ParentSpec2>| {
            let first_sender = bridge.enqueue_match_result();
            let second_sender = bridge.enqueue_match_result();
            let first_fidl = make_fidl_spec(name, vec![make_default_parent_spec()], None);
            let second_fidl = make_fidl_spec(name, second_parents, None);

            futures::join!(
                async {
                    let result = manager.add_spec(first_fidl, Box::new(FakeNodeManager)).await;
                    second_sender.send(Ok(None)).unwrap();
                    result
                },
                async {
                    first_sender.send(Ok(None)).unwrap();
                    manager.add_spec(second_fidl, Box::new(FakeNodeManager)).await
                },
            )
        };

        // Two overlapping identical calls: both return Ok(()) and preserve the first spec.
        let (first_result, second_result) =
            run_overlapping(TEST_SPEC_NAME, vec![make_default_parent_spec()]).await;
        assert_eq!(first_result, Ok(()));
        assert_eq!(second_result, Ok(()));
        assert_eq!(bridge.match_calls(), 2);

        // Two overlapping conflicting calls: first succeeds, second returns AlreadyExists and
        // preserves the first spec.
        const CONFLICTING_SPEC_NAME: &str = "conflicting_spec";
        let conflicting_parent = make_modified_parent_spec(|parent| {
            parent.properties[0].value = fdf::NodePropertyValue::IntValue(TEST_PROPERTY_VALUE + 1);
        });
        let (first_result, second_result) =
            run_overlapping(CONFLICTING_SPEC_NAME, vec![conflicting_parent.clone()]).await;
        assert_eq!(first_result, Ok(()));
        assert_eq!(second_result, Err(fdf::CompositeNodeSpecError::AlreadyExists));
        assert_eq!(bridge.match_calls(), 4);

        // Confirm the first spec remained stored and the conflicting one did not overwrite it.
        let first_duplicate_fidl =
            make_fidl_spec(CONFLICTING_SPEC_NAME, vec![make_default_parent_spec()], None);
        assert_eq!(manager.add_spec(first_duplicate_fidl, Box::new(FakeNodeManager)).await, Ok(()));
        let second_duplicate_fidl =
            make_fidl_spec(CONFLICTING_SPEC_NAME, vec![conflicting_parent], None);
        assert_eq!(
            manager.add_spec(second_duplicate_fidl, Box::new(FakeNodeManager)).await,
            Err(fdf::CompositeNodeSpecError::AlreadyExists)
        );
        assert_eq!(bridge.match_calls(), 4);
    }

    #[fuchsia::test]
    async fn test_add_duplicate_identical_spec_preserves_bound_parent() {
        let bridge = FakeBridge::default();
        let manager = CompositeNodeSpecManager::new(Box::new(bridge.clone()));

        let matched_driver = fdf::CompositeDriverMatch {
            composite_driver: Some(fdf::CompositeDriverInfo {
                composite_name: Some("test_composite".to_string()),
                driver_info: Some(fdf::DriverInfo {
                    url: Some("fuchsia-boot:///#meta/test.cm".to_string()),
                    colocate: Some(false),
                    package_type: Some(fdf::DriverPackageType::Boot),
                    is_fallback: Some(false),
                    device_categories: Some(vec![]),
                    driver_framework_version: Some(2),
                    is_disabled: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            parent_names: Some(vec!["parent_0".to_string(), "parent_1".to_string()]),
            primary_parent_index: Some(0),
            ..Default::default()
        };
        bridge.set_matched_driver(Some(matched_driver.clone()));

        let parents = vec![
            make_default_parent_spec(),
            make_modified_parent_spec(|parent| {
                parent.bind_rules[0].values =
                    vec![fdf::NodePropertyValue::IntValue(TEST_BIND_VALUE + 1)];
            }),
        ];
        let fidl_spec = make_fidl_spec(TEST_SPEC_NAME, parents.clone(), None);
        assert_eq!(manager.add_spec(fidl_spec, Box::new(FakeNodeManager)).await, Ok(()));
        assert_eq!(bridge.match_calls(), 1);
        bridge.set_matched_driver(None);

        let parent_node = Node::new("parent_0", Weak::new(), Box::new(FakeNodeManager));
        let composite_parent = fdf::CompositeParent {
            composite: Some(fdf::CompositeInfo {
                spec: Some(fdf::CompositeNodeSpec {
                    name: Some(TEST_SPEC_NAME.to_string()),
                    parents2: Some(parents.clone()),
                    ..Default::default()
                }),
                matched_driver: Some(matched_driver),
                ..Default::default()
            }),
            index: Some(0),
            ..Default::default()
        };

        assert!(
            manager
                .bind_parent_spec(
                    std::slice::from_ref(&composite_parent),
                    Rc::downgrade(&parent_node),
                    false,
                )
                .is_ok()
        );
        assert_eq!(
            manager.get_composite_info()[0].parent_monikers,
            Some(vec![Some("parent_0".to_string()), None])
        );

        let duplicate_fidl_spec = make_fidl_spec(TEST_SPEC_NAME, parents, None);
        assert_eq!(manager.add_spec(duplicate_fidl_spec, Box::new(FakeNodeManager)).await, Ok(()));
        assert_eq!(bridge.match_calls(), 1);
        assert!(manager.get_composite_specs_info(Some(TEST_SPEC_NAME))[0].matched_driver.is_some());
        assert_eq!(
            manager.get_composite_info()[0].parent_monikers,
            Some(vec![Some("parent_0".to_string()), None])
        );
        assert_eq!(
            manager
                .bind_parent_spec(
                    std::slice::from_ref(&composite_parent),
                    Rc::downgrade(&parent_node),
                    false,
                )
                .err(),
            Some(zx::Status::NOT_FOUND)
        );
    }
}
