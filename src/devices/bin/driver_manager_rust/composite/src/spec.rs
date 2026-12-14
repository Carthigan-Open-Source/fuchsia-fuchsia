// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::parent_set_collector::ParentSetCollector;
use driver_manager_node::{Node, NodeManager, NodeProperty, NodePropertyValue};
use fidl_fuchsia_driver_development as fdd;
use fidl_fuchsia_driver_framework as fdf;
use flyweights::FlyStr;
use futures::channel::oneshot;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Condition {
    Unknown = 0,
    Accept = 1,
    Reject = 2,
}

impl std::convert::From<fdf::Condition> for Condition {
    fn from(source: fdf::Condition) -> Self {
        match source {
            fdf::Condition::Unknown => Self::Unknown,
            fdf::Condition::Accept => Self::Accept,
            fdf::Condition::Reject => Self::Reject,
        }
    }
}

impl std::convert::From<Condition> for fdf::Condition {
    fn from(source: Condition) -> fdf::Condition {
        match source {
            Condition::Unknown => fdf::Condition::Unknown,
            Condition::Accept => fdf::Condition::Accept,
            Condition::Reject => fdf::Condition::Reject,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct BindRule {
    pub key: FlyStr,
    pub condition: Condition,
    pub values: Vec<NodePropertyValue>,
}

impl std::convert::From<fdf::BindRule2> for BindRule {
    fn from(source: fdf::BindRule2) -> Self {
        Self {
            key: FlyStr::new(source.key),
            condition: source.condition.into(),
            values: source.values.into_iter().map(|v| v.into()).collect(),
        }
    }
}

impl std::convert::From<BindRule> for fdf::BindRule2 {
    fn from(source: BindRule) -> fdf::BindRule2 {
        fdf::BindRule2 {
            key: source.key.to_string(),
            condition: source.condition.into(),
            values: source.values.into_iter().map(|v| v.into()).collect(),
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct ParentSpec {
    pub bind_rules: Vec<BindRule>,
    pub properties: Vec<NodeProperty>,
}

impl std::convert::From<fdf::ParentSpec2> for ParentSpec {
    fn from(source: fdf::ParentSpec2) -> Self {
        Self {
            bind_rules: source.bind_rules.into_iter().map(|b| b.into()).collect(),
            properties: source.properties.into_iter().map(|p| p.into()).collect(),
        }
    }
}

impl std::convert::From<ParentSpec> for fdf::ParentSpec2 {
    fn from(source: ParentSpec) -> fdf::ParentSpec2 {
        fdf::ParentSpec2 {
            bind_rules: source.bind_rules.into_iter().map(|b| b.into()).collect(),
            properties: source.properties.into_iter().map(|p| p.into()).collect(),
        }
    }
}

const BIND_PROTOCOL_KEY: &str = "fuchsia.BIND_PROTOCOL";

trait BindValueMatch {
    fn matches_prop(&self, prop_val: &fdf::NodePropertyValue) -> bool;
    fn is_bool_false(&self) -> bool;
}

impl BindValueMatch for NodePropertyValue {
    fn matches_prop(&self, prop_val: &fdf::NodePropertyValue) -> bool {
        match (self, prop_val) {
            (NodePropertyValue::IntValue(a), fdf::NodePropertyValue::IntValue(b)) => a == b,
            (NodePropertyValue::StringValue(a), fdf::NodePropertyValue::StringValue(b)) => {
                a.as_str() == b.as_str()
            }
            (NodePropertyValue::BoolValue(a), fdf::NodePropertyValue::BoolValue(b)) => a == b,
            (NodePropertyValue::EnumValue(a), fdf::NodePropertyValue::EnumValue(b)) => {
                a.as_str() == b.as_str()
            }
            _ => false,
        }
    }

    fn is_bool_false(&self) -> bool {
        matches!(self, NodePropertyValue::BoolValue(false))
    }
}

impl BindValueMatch for fdf::NodePropertyValue {
    fn matches_prop(&self, prop_val: &fdf::NodePropertyValue) -> bool {
        match (self, prop_val) {
            (fdf::NodePropertyValue::IntValue(a), fdf::NodePropertyValue::IntValue(b)) => a == b,
            (fdf::NodePropertyValue::StringValue(a), fdf::NodePropertyValue::StringValue(b)) => {
                a == b
            }
            (fdf::NodePropertyValue::BoolValue(a), fdf::NodePropertyValue::BoolValue(b)) => a == b,
            (fdf::NodePropertyValue::EnumValue(a), fdf::NodePropertyValue::EnumValue(b)) => a == b,
            _ => false,
        }
    }

    fn is_bool_false(&self) -> bool {
        matches!(self, fdf::NodePropertyValue::BoolValue(false))
    }
}

pub fn build_node_property_map(
    properties: &[fdf::NodeProperty2],
) -> Option<HashMap<&str, &fdf::NodePropertyValue>> {
    let mut prop_map: HashMap<&str, &fdf::NodePropertyValue> =
        HashMap::with_capacity(properties.len());
    for prop in properties {
        if prop.key == BIND_PROTOCOL_KEY {
            prop_map.insert(prop.key.as_str(), &prop.value);
        } else if let Some(&existing) = prop_map.get(prop.key.as_str()) {
            if existing != &prop.value {
                return None;
            }
        } else {
            prop_map.insert(prop.key.as_str(), &prop.value);
        }
    }
    Some(prop_map)
}

fn eval_bind_rule<V: BindValueMatch>(
    key: &str,
    condition: Condition,
    values: &[V],
    prop_map: &HashMap<&str, &fdf::NodePropertyValue>,
) -> bool {
    match (condition, prop_map.get(key).copied()) {
        (Condition::Accept, Some(prop_val)) => values.iter().any(|v| v.matches_prop(prop_val)),
        (Condition::Accept, None) => values.iter().any(BindValueMatch::is_bool_false),
        (Condition::Reject, Some(prop_val)) => !values.iter().any(|v| v.matches_prop(prop_val)),
        (Condition::Reject, None) => true,
        (Condition::Unknown, _) => false,
    }
}

fn parent_spec_matches_with_map(
    parent_spec: &fdf::ParentSpec2,
    prop_map: &HashMap<&str, &fdf::NodePropertyValue>,
) -> bool {
    if parent_spec.bind_rules.is_empty() {
        return false;
    }
    parent_spec.bind_rules.iter().all(|rule| {
        eval_bind_rule(rule.key.as_str(), rule.condition.into(), &rule.values, prop_map)
    })
}

pub fn any_parent_spec_matches(
    parent_specs: &[fdf::ParentSpec2],
    properties: &[fdf::NodeProperty2],
) -> bool {
    if parent_specs.is_empty() {
        return false;
    }
    let Some(prop_map) = build_node_property_map(properties) else {
        return false;
    };
    parent_specs.iter().any(|spec| parent_spec_matches_with_map(spec, &prop_map))
}

impl ParentSpec {
    pub fn matches_with_property_map(
        &self,
        prop_map: &HashMap<&str, &fdf::NodePropertyValue>,
    ) -> bool {
        if self.bind_rules.is_empty() {
            return false;
        }
        self.bind_rules
            .iter()
            .all(|rule| eval_bind_rule(rule.key.as_str(), rule.condition, &rule.values, prop_map))
    }
}

pub struct CompositeNodeSpec {
    name: String,
    parent_specs: Vec<ParentSpec>,
    parent_nodes: Vec<Option<Weak<Node>>>,
    parent_set_collector: Option<ParentSetCollector>,
    node_manager: Box<dyn NodeManager>,
    matched_driver: Option<fdf::CompositeDriverMatch>,
    driver_host_name_for_colocation: String,
}

impl CompositeNodeSpec {
    pub fn new(
        name: String,
        parent_specs: Vec<fdf::ParentSpec2>,
        node_manager: Box<dyn NodeManager>,
        driver_host_name_for_colocation: String,
    ) -> Self {
        let parent_nodes = vec![None; parent_specs.len()];
        Self {
            name,
            parent_specs: parent_specs.into_iter().map(|p| p.into()).collect(),
            parent_nodes,
            parent_set_collector: None,
            node_manager,
            matched_driver: None,
            driver_host_name_for_colocation,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn has_same_definition(&self, other: &Self) -> bool {
        self.name == other.name
            && self.driver_host_name_for_colocation == other.driver_host_name_for_colocation
            && self.parent_specs == other.parent_specs
    }

    pub fn matched_driver(&self) -> Option<&fdf::CompositeDriverMatch> {
        self.matched_driver.as_ref()
    }

    pub fn set_matched_driver(&mut self, matched_driver: Option<fdf::CompositeDriverMatch>) {
        self.matched_driver = matched_driver;
    }

    pub fn matched_driver_url(&self) -> Option<&str> {
        self.matched_driver
            .as_ref()
            .and_then(|md| md.composite_driver.as_ref())
            .and_then(|cd| cd.driver_info.as_ref())
            .and_then(|di| di.url.as_deref())
    }

    pub fn parent_specs_fidl(&self) -> Vec<fdf::ParentSpec2> {
        self.parent_specs.iter().cloned().map(|p| p.into()).collect()
    }

    pub fn parent_properties_fidl(&self) -> Vec<Vec<fdf::NodeProperty2>> {
        self.parent_specs
            .iter()
            .map(|p| p.properties.iter().cloned().map(Into::into).collect())
            .collect()
    }

    fn build_composite_spec_info(&self, parents2: Vec<fdf::ParentSpec2>) -> fdf::CompositeInfo {
        fdf::CompositeInfo {
            spec: Some(fdf::CompositeNodeSpec {
                name: Some(self.name.clone()),
                parents2: Some(parents2),
                driver_host: (!self.driver_host_name_for_colocation.is_empty())
                    .then(|| self.driver_host_name_for_colocation.clone()),
                ..Default::default()
            }),
            matched_driver: self.matched_driver.clone(),
            ..Default::default()
        }
    }

    pub fn get_composite_spec_info(&self) -> fdf::CompositeInfo {
        self.build_composite_spec_info(self.parent_specs_fidl())
    }

    pub fn get_stripped_composite_spec_info(&self) -> fdf::CompositeInfo {
        let stripped_parents = (0..self.parent_specs.len())
            .map(|_| fdf::ParentSpec2 { bind_rules: Vec::new(), properties: Vec::new() })
            .collect();
        self.build_composite_spec_info(stripped_parents)
    }

    pub fn match_parent_specs_with_property_map(
        &self,
        prop_map: &HashMap<&str, &fdf::NodePropertyValue>,
    ) -> Vec<fdf::CompositeParent> {
        if self.matched_driver.is_none() {
            return Vec::new();
        }
        let mut matches = Vec::new();
        let mut composite_info: Option<fdf::CompositeInfo> = None;
        for (index, parent_spec) in self.parent_specs.iter().enumerate() {
            if parent_spec.matches_with_property_map(prop_map) {
                let composite = composite_info
                    .get_or_insert_with(|| self.get_stripped_composite_spec_info())
                    .clone();
                matches.push(fdf::CompositeParent {
                    composite: Some(composite),
                    index: Some(index as u32),
                    ..Default::default()
                });
            }
        }
        matches
    }

    fn bind_parent_impl(
        &mut self,
        composite_parent: fdf::CompositeParent,
        node_ptr: Weak<Node>,
    ) -> Result<Option<Weak<Node>>, zx::Status> {
        if self.matched_driver.is_none() {
            self.matched_driver = composite_parent.composite.and_then(|c| c.matched_driver);
        }

        let matched_driver = self.matched_driver.as_ref().ok_or(zx::Status::INVALID_ARGS)?;
        let parent_names = matched_driver.parent_names.as_ref().ok_or(zx::Status::INVALID_ARGS)?;
        let primary_index = matched_driver.primary_parent_index.unwrap_or(0);

        if self.parent_set_collector.is_none() {
            self.parent_set_collector = Some(ParentSetCollector::new(
                self.name.clone(),
                parent_names.clone(),
                primary_index,
                self.driver_host_name_for_colocation.clone(),
            ));
        }

        let collector = self.parent_set_collector.as_mut().unwrap();
        let index = composite_parent.index.unwrap();
        let properties = self.parent_specs[index as usize].properties.clone();
        collector.add_node(index, properties, node_ptr)?;

        match collector.try_to_assemble(self.node_manager.clone_box()) {
            Ok(node) => Ok(Some(Rc::downgrade(&node))),
            Err(zx::Status::SHOULD_WAIT) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn bind_parent(
        &mut self,
        composite_parent: fdf::CompositeParent,
        node_ptr: Weak<Node>,
    ) -> Result<Option<Weak<Node>>, zx::Status> {
        let node_index = composite_parent.index.unwrap() as usize;
        if node_index >= self.parent_nodes.len() {
            return Err(zx::Status::OUT_OF_RANGE);
        }

        if let Some(current_at_index) = &self.parent_nodes[node_index]
            && current_at_index.upgrade().is_some()
        {
            return Err(zx::Status::ALREADY_BOUND);
        }

        let result = self.bind_parent_impl(composite_parent, node_ptr.clone());
        if result.is_ok() {
            self.parent_nodes[node_index] = Some(node_ptr);
        }
        result
    }

    pub fn get_composite_info(&self) -> fdd::CompositeNodeInfo {
        let mut info = fdd::CompositeNodeInfo {
            composite: Some(fdd::CompositeInfo::Composite(self.get_composite_spec_info())),
            ..Default::default()
        };

        if self.parent_set_collector.is_none() {
            info.parent_topological_paths = Some(vec![None; self.parent_nodes.len()]);
            info.parent_monikers = Some(vec![None; self.parent_nodes.len()]);
            return info;
        }

        let collector = self.parent_set_collector.as_ref().unwrap();
        info.parent_topological_paths = Some(collector.get_parent_topological_paths());
        info.parent_monikers = Some(collector.get_parent_monikers());

        if let Some(node_weak) = collector.completed_composite_node()
            && let Some(node) = node_weak.upgrade()
        {
            info.topological_path = Some(node.make_topological_path(false));
            info.moniker = Some(node.make_component_moniker());
        }
        info
    }

    pub fn remove(&mut self, callback: oneshot::Sender<Result<(), zx::Status>>) {
        self.parent_nodes = vec![None; self.parent_specs.len()];
        self.matched_driver = None;
        let Some(collector) = self.parent_set_collector.as_mut() else {
            let _ = callback.send(Ok(()));
            return;
        };

        collector.release_nodes();
        let completed_node = collector.completed_composite_node().and_then(|w| w.upgrade());
        self.parent_set_collector = None;

        if let Some(node) = completed_node {
            node.remove_composite_node_for_rebind(callback);
        } else {
            let _ = callback.send(Ok(()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind_rule(
        key: &str,
        condition: fdf::Condition,
        values: Vec<fdf::NodePropertyValue>,
    ) -> fdf::BindRule2 {
        fdf::BindRule2 { key: key.to_string(), condition, values }
    }

    fn accept_rule(key: &str, values: Vec<fdf::NodePropertyValue>) -> fdf::BindRule2 {
        bind_rule(key, fdf::Condition::Accept, values)
    }

    fn reject_rule(key: &str, values: Vec<fdf::NodePropertyValue>) -> fdf::BindRule2 {
        bind_rule(key, fdf::Condition::Reject, values)
    }

    fn parent_spec(bind_rules: Vec<fdf::BindRule2>) -> fdf::ParentSpec2 {
        fdf::ParentSpec2 { bind_rules, properties: vec![] }
    }

    fn prop(key: &str, value: fdf::NodePropertyValue) -> fdf::NodeProperty2 {
        fdf::NodeProperty2 { key: key.to_string(), value }
    }

    #[test]
    fn test_any_parent_spec_matches_empty_specs_or_bind_rules_returns_false() {
        assert!(!any_parent_spec_matches(&[], &[prop("k", fdf::NodePropertyValue::IntValue(1))]));
        assert!(!any_parent_spec_matches(
            &[parent_spec(vec![])],
            &[prop("k", fdf::NodePropertyValue::IntValue(1))],
        ));
    }

    #[test]
    fn test_any_parent_spec_matches_accept_reject_and_unknown() {
        let specs = [parent_spec(vec![
            accept_rule("a", vec![fdf::NodePropertyValue::IntValue(1)]),
            reject_rule("b", vec![fdf::NodePropertyValue::StringValue("bad".into())]),
        ])];
        assert!(any_parent_spec_matches(
            &specs,
            &[
                prop("a", fdf::NodePropertyValue::IntValue(1)),
                prop("b", fdf::NodePropertyValue::StringValue("good".into())),
            ],
        ));
        assert!(any_parent_spec_matches(&specs, &[prop("a", fdf::NodePropertyValue::IntValue(1))]));
        assert!(!any_parent_spec_matches(
            &specs,
            &[
                prop("a", fdf::NodePropertyValue::IntValue(1)),
                prop("b", fdf::NodePropertyValue::StringValue("bad".into())),
            ],
        ));

        let unknown_spec = [parent_spec(vec![bind_rule(
            "a",
            fdf::Condition::Unknown,
            vec![fdf::NodePropertyValue::IntValue(1)],
        )])];
        assert!(!any_parent_spec_matches(&unknown_spec, &[]));
        assert!(!any_parent_spec_matches(
            &unknown_spec,
            &[prop("a", fdf::NodePropertyValue::IntValue(1))],
        ));
    }

    #[test]
    fn test_any_parent_spec_matches_multiple_specs() {
        let specs = [
            parent_spec(vec![accept_rule("k", vec![fdf::NodePropertyValue::IntValue(1)])]),
            parent_spec(vec![accept_rule("k", vec![fdf::NodePropertyValue::IntValue(2)])]),
        ];
        assert!(any_parent_spec_matches(&specs, &[prop("k", fdf::NodePropertyValue::IntValue(2))]));
        assert!(!any_parent_spec_matches(
            &specs,
            &[prop("k", fdf::NodePropertyValue::IntValue(3))],
        ));
    }

    #[test]
    fn test_any_parent_spec_matches_accept_and_reject_bool_false_on_absent_property() {
        let accept_false = [parent_spec(vec![accept_rule(
            "flag",
            vec![fdf::NodePropertyValue::BoolValue(false)],
        )])];
        assert!(any_parent_spec_matches(&accept_false, &[]));
        assert!(any_parent_spec_matches(
            &accept_false,
            &[prop("flag", fdf::NodePropertyValue::BoolValue(false))],
        ));
        assert!(!any_parent_spec_matches(
            &accept_false,
            &[prop("flag", fdf::NodePropertyValue::BoolValue(true))],
        ));

        let reject_false = [parent_spec(vec![reject_rule(
            "flag",
            vec![fdf::NodePropertyValue::BoolValue(false)],
        )])];
        assert!(any_parent_spec_matches(&reject_false, &[]));
        assert!(!any_parent_spec_matches(
            &reject_false,
            &[prop("flag", fdf::NodePropertyValue::BoolValue(false))],
        ));
        assert!(any_parent_spec_matches(
            &reject_false,
            &[prop("flag", fdf::NodePropertyValue::BoolValue(true))],
        ));
    }

    #[test]
    fn test_any_parent_spec_matches_duplicate_protocol_and_non_protocol_properties() {
        let proto_specs = [parent_spec(vec![accept_rule(
            BIND_PROTOCOL_KEY,
            vec![fdf::NodePropertyValue::IntValue(2)],
        )])];
        // Duplicate BIND_PROTOCOL uses last property value.
        assert!(any_parent_spec_matches(
            &proto_specs,
            &[
                prop(BIND_PROTOCOL_KEY, fdf::NodePropertyValue::IntValue(1)),
                prop(BIND_PROTOCOL_KEY, fdf::NodePropertyValue::IntValue(2)),
            ],
        ));
        assert!(!any_parent_spec_matches(
            &proto_specs,
            &[
                prop(BIND_PROTOCOL_KEY, fdf::NodePropertyValue::IntValue(2)),
                prop(BIND_PROTOCOL_KEY, fdf::NodePropertyValue::IntValue(1)),
            ],
        ));

        // Identical duplicate non-protocol properties succeed; conflicting ones fail matching.
        let dup_specs =
            [parent_spec(vec![accept_rule("k", vec![fdf::NodePropertyValue::IntValue(1)])])];
        assert!(any_parent_spec_matches(
            &dup_specs,
            &[
                prop("k", fdf::NodePropertyValue::IntValue(1)),
                prop("k", fdf::NodePropertyValue::IntValue(1)),
            ],
        ));
        assert!(!any_parent_spec_matches(
            &dup_specs,
            &[
                prop("k", fdf::NodePropertyValue::IntValue(1)),
                prop("k", fdf::NodePropertyValue::IntValue(2)),
            ],
        ));
    }
}
