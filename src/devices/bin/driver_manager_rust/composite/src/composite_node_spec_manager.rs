// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{CompositeManagerBridge, CompositeNodeSpec};
use driver_manager_bind::{BindSpecResult, CompositeNodeAndDriver};
use driver_manager_node::Node;
use fidl_fuchsia_driver_development as fdd;
use fidl_fuchsia_driver_framework as fdf;
use futures::channel::oneshot;
use log::{error, info, warn};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Weak;

pub struct CompositeNodeSpecManager {
    bridge: Box<dyn CompositeManagerBridge>,
    specs: RefCell<HashMap<String, CompositeNodeSpec>>,
}

impl CompositeNodeSpecManager {
    pub fn new(bridge: Box<dyn CompositeManagerBridge>) -> Self {
        Self { bridge, specs: RefCell::new(HashMap::new()) }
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
        spec: CompositeNodeSpec,
    ) -> Result<(), fdf::CompositeNodeSpecError> {
        assert_eq!(spec.name(), fidl_spec.name.as_deref().unwrap());
        if let Some(result) = self.check_existing_spec(&spec) {
            return result;
        }

        let parents = fidl_spec.parents2.clone().unwrap_or_default();
        let index_result = self.bridge.add_spec_to_driver_index(fidl_spec).await;
        if matches!(index_result, Ok(()) | Err(zx::Status::ALREADY_EXISTS))
            && let Some(result) = self.check_existing_spec(&spec)
        {
            return result;
        }
        if let Err(e) = index_result {
            error!("Failed to add composite node spec to driver index: {}", e);
            return Err(fdf::CompositeNodeSpecError::DriverIndexFailure);
        }

        self.specs.borrow_mut().insert(spec.name().to_string(), spec);
        self.bridge.bind_nodes_for_parent_specs(&parents).await;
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

    pub async fn rebind(
        &self,
        spec_name: String,
        restart_driver_url_suffix: Option<String>,
    ) -> Result<(), zx::Status> {
        if !self.specs.borrow().contains_key(&spec_name) {
            warn!("Spec {} is not available for rebind", spec_name);
            return Err(zx::Status::NOT_FOUND);
        }

        self.bridge
            .request_rebind_from_driver_index(spec_name.clone(), restart_driver_url_suffix)
            .await?;

        self.on_request_rebind_complete(spec_name).await
    }

    async fn on_request_rebind_complete(&self, spec_name: String) -> Result<(), zx::Status> {
        let rx = {
            let mut specs = self.specs.borrow_mut();
            let spec = specs.get_mut(&spec_name).unwrap();

            let (tx, rx) = oneshot::channel();
            spec.remove(tx);
            rx
        };
        rx.await.map_err(|_| zx::Status::INTERNAL)??;

        log::debug!("Rebinding composite node spec {}", spec_name);
        self.bridge.bind_nodes_for_composite_node_spec().await;
        Ok(())
    }

    pub fn get_composite_info(&self) -> Vec<fdd::CompositeNodeInfo> {
        self.specs.borrow().values().map(|spec| spec.get_composite_info()).collect()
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

    type AddSpecResultReceiver = oneshot::Receiver<Result<(), zx::Status>>;

    #[derive(Clone, Default)]
    struct FakeBridge {
        add_spec_calls: Rc<Cell<usize>>,
        pending_add_spec_results: Rc<RefCell<VecDeque<AddSpecResultReceiver>>>,
    }

    impl FakeBridge {
        fn add_spec_calls(&self) -> usize {
            self.add_spec_calls.get()
        }

        fn enqueue_add_spec_result(&self) -> oneshot::Sender<Result<(), zx::Status>> {
            let (sender, receiver) = oneshot::channel();
            self.pending_add_spec_results.borrow_mut().push_back(receiver);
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

        async fn add_spec_to_driver_index(
            &self,
            _spec: fdf::CompositeNodeSpec,
        ) -> Result<(), zx::Status> {
            self.add_spec_calls.set(self.add_spec_calls.get() + 1);
            let receiver = self.pending_add_spec_results.borrow_mut().pop_front();
            match receiver {
                Some(receiver) => receiver.await.unwrap(),
                None => Ok(()),
            }
        }

        async fn request_rebind_from_driver_index(
            &self,
            _spec: String,
            _driver_url_suffix: Option<String>,
        ) -> Result<(), zx::Status> {
            Ok(())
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

    fn make_spec_pair(
        name: &str,
        parents: Vec<fdf::ParentSpec2>,
        driver_host: Option<&str>,
    ) -> (fdf::CompositeNodeSpec, CompositeNodeSpec) {
        let fidl_spec = fdf::CompositeNodeSpec {
            name: Some(name.to_string()),
            parents2: Some(parents.clone()),
            driver_host: driver_host.map(str::to_string),
            ..Default::default()
        };
        let spec = CompositeNodeSpec::new(
            name.to_string(),
            parents,
            Box::new(FakeNodeManager),
            driver_host.unwrap_or_default().to_string(),
        );
        (fidl_spec, spec)
    }

    #[fuchsia::test]
    async fn test_add_duplicate_identical_spec_succeeds() {
        let bridge = FakeBridge::default();
        let manager = CompositeNodeSpecManager::new(Box::new(bridge.clone()));

        let (fidl_spec, spec) =
            make_spec_pair(TEST_SPEC_NAME, vec![make_default_parent_spec()], None);
        assert_eq!(manager.add_spec(fidl_spec, spec).await, Ok(()));
        assert_eq!(bridge.add_spec_calls(), 1);

        let (duplicate_fidl_spec, duplicate_spec) =
            make_spec_pair(TEST_SPEC_NAME, vec![make_default_parent_spec()], None);
        assert_eq!(manager.add_spec(duplicate_fidl_spec, duplicate_spec).await, Ok(()));
        assert_eq!(bridge.add_spec_calls(), 1);

        // Verify the same idempotent behavior when a non-empty driver_host is set.
        const COLOCATED_SPEC_NAME: &str = "colocated_spec";
        let (fidl_spec, spec) =
            make_spec_pair(COLOCATED_SPEC_NAME, vec![make_default_parent_spec()], Some("host-a"));
        assert_eq!(manager.add_spec(fidl_spec, spec).await, Ok(()));
        assert_eq!(bridge.add_spec_calls(), 2);

        let (duplicate_fidl_spec, duplicate_spec) =
            make_spec_pair(COLOCATED_SPEC_NAME, vec![make_default_parent_spec()], Some("host-a"));
        assert_eq!(manager.add_spec(duplicate_fidl_spec, duplicate_spec).await, Ok(()));
        assert_eq!(bridge.add_spec_calls(), 2);
    }

    #[fuchsia::test]
    async fn test_add_duplicate_different_spec_returns_already_exists() {
        let bridge = FakeBridge::default();
        let manager = CompositeNodeSpecManager::new(Box::new(bridge.clone()));

        let (fidl_spec, spec) =
            make_spec_pair(TEST_SPEC_NAME, vec![make_default_parent_spec()], None);
        assert_eq!(manager.add_spec(fidl_spec, spec).await, Ok(()));
        assert_eq!(bridge.add_spec_calls(), 1);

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
            let (duplicate_fidl_spec, duplicate_spec) =
                make_spec_pair(TEST_SPEC_NAME, parents, driver_host);
            assert_eq!(
                manager.add_spec(duplicate_fidl_spec, duplicate_spec).await,
                Err(fdf::CompositeNodeSpecError::AlreadyExists)
            );
            assert_eq!(bridge.add_spec_calls(), 1);
        }

        // For a spec with a non-empty driver_host, re-adding with empty or a different host fails.
        const COLOCATED_SPEC_NAME: &str = "colocated_spec";
        let (fidl_spec, spec) =
            make_spec_pair(COLOCATED_SPEC_NAME, vec![make_default_parent_spec()], Some("host-a"));
        assert_eq!(manager.add_spec(fidl_spec, spec).await, Ok(()));
        assert_eq!(bridge.add_spec_calls(), 2);

        for driver_host in [None, Some(""), Some("host-b")] {
            let (duplicate_fidl_spec, duplicate_spec) =
                make_spec_pair(COLOCATED_SPEC_NAME, vec![make_default_parent_spec()], driver_host);
            assert_eq!(
                manager.add_spec(duplicate_fidl_spec, duplicate_spec).await,
                Err(fdf::CompositeNodeSpecError::AlreadyExists)
            );
            assert_eq!(bridge.add_spec_calls(), 2);
        }
    }

    #[fuchsia::test]
    async fn test_overlapping_add_spec() {
        let bridge = FakeBridge::default();
        let manager = CompositeNodeSpecManager::new(Box::new(bridge.clone()));

        let run_overlapping = async |name: &str, second_parents: Vec<fdf::ParentSpec2>| {
            let first_sender = bridge.enqueue_add_spec_result();
            let second_sender = bridge.enqueue_add_spec_result();
            let (first_fidl, first_spec) =
                make_spec_pair(name, vec![make_default_parent_spec()], None);
            let (second_fidl, second_spec) = make_spec_pair(name, second_parents, None);

            futures::join!(
                async {
                    let result = manager.add_spec(first_fidl, first_spec).await;
                    second_sender.send(Err(zx::Status::ALREADY_EXISTS)).unwrap();
                    result
                },
                async {
                    first_sender.send(Ok(())).unwrap();
                    manager.add_spec(second_fidl, second_spec).await
                },
            )
        };

        // Two overlapping identical calls: first succeeds, second gets ALREADY_EXISTS from driver
        // index after the first has inserted -> both return Ok(()).
        let (first_result, second_result) =
            run_overlapping(TEST_SPEC_NAME, vec![make_default_parent_spec()]).await;
        assert_eq!(first_result, Ok(()));
        assert_eq!(second_result, Ok(()));
        assert_eq!(bridge.add_spec_calls(), 2);

        // Two overlapping conflicting calls: first succeeds, second gets ALREADY_EXISTS from driver
        // index -> second returns AlreadyExists (not DriverIndexFailure) and first remains stored.
        const CONFLICTING_SPEC_NAME: &str = "conflicting_spec";
        let conflicting_parent = make_modified_parent_spec(|parent| {
            parent.properties[0].value = fdf::NodePropertyValue::IntValue(TEST_PROPERTY_VALUE + 1);
        });
        let (first_result, second_result) =
            run_overlapping(CONFLICTING_SPEC_NAME, vec![conflicting_parent.clone()]).await;
        assert_eq!(first_result, Ok(()));
        assert_eq!(second_result, Err(fdf::CompositeNodeSpecError::AlreadyExists));
        assert_eq!(bridge.add_spec_calls(), 4);

        // Confirm the first spec remained stored and the conflicting one did not overwrite it.
        let (first_duplicate_fidl, first_duplicate_spec) =
            make_spec_pair(CONFLICTING_SPEC_NAME, vec![make_default_parent_spec()], None);
        assert_eq!(manager.add_spec(first_duplicate_fidl, first_duplicate_spec).await, Ok(()));
        let (second_duplicate_fidl, second_duplicate_spec) =
            make_spec_pair(CONFLICTING_SPEC_NAME, vec![conflicting_parent], None);
        assert_eq!(
            manager.add_spec(second_duplicate_fidl, second_duplicate_spec).await,
            Err(fdf::CompositeNodeSpecError::AlreadyExists)
        );
        assert_eq!(bridge.add_spec_calls(), 4);
    }

    #[fuchsia::test]
    async fn test_add_duplicate_identical_spec_preserves_bound_parent() {
        let bridge = FakeBridge::default();
        let manager = CompositeNodeSpecManager::new(Box::new(bridge.clone()));

        let parents = vec![
            make_default_parent_spec(),
            make_modified_parent_spec(|parent| {
                parent.bind_rules[0].values =
                    vec![fdf::NodePropertyValue::IntValue(TEST_BIND_VALUE + 1)];
            }),
        ];
        let (fidl_spec, spec) = make_spec_pair(TEST_SPEC_NAME, parents.clone(), None);
        assert_eq!(manager.add_spec(fidl_spec, spec).await, Ok(()));
        assert_eq!(bridge.add_spec_calls(), 1);

        let parent_node = Node::new("parent_0", Weak::new(), Box::new(FakeNodeManager));
        let composite_parent = fdf::CompositeParent {
            composite: Some(fdf::CompositeInfo {
                spec: Some(fdf::CompositeNodeSpec {
                    name: Some(TEST_SPEC_NAME.to_string()),
                    parents2: Some(parents.clone()),
                    ..Default::default()
                }),
                matched_driver: Some(fdf::CompositeDriverMatch {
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
                }),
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

        let (duplicate_fidl_spec, duplicate_spec) = make_spec_pair(TEST_SPEC_NAME, parents, None);
        assert_eq!(manager.add_spec(duplicate_fidl_spec, duplicate_spec).await, Ok(()));
        assert_eq!(bridge.add_spec_calls(), 1);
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
