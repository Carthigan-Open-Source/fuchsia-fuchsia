// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::match_common::{get_composite_rules_from_composite_driver, node_to_device_property};
use crate::resolved_driver::ResolvedDriver;
use crate::rkyv_ext;
use bind::compiler::Symbol;
use bind::compiler::symbol_table::{get_deprecated_key_identifier_str, get_deprecated_key_value};
use bind::interpreter::decode_bind_rules::DecodedCompositeBindRules;
use bind::interpreter::match_bind::{
    DeviceProperties, MatchBindData, PropertyKey, PropertyKeyLookup, PropertyKeyRef, match_bind,
};
use fidl_fuchsia_driver_framework as fdf;
use std::collections::{BTreeMap, HashMap, btree_map};
use zx::Status;
use zx::sys::zx_status_t;

pub type BindRules = BTreeMap<PropertyKey, BindRuleCondition>;

#[derive(Clone, Debug, Eq, Hash, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Hash, PartialEq, Eq))]
pub struct BindRuleCondition {
    #[rkyv(with = rkyv_ext::ConditionDef)]
    pub condition: fdf::Condition,
    #[rkyv(with = rkyv::with::Map<rkyv_ext::SymbolDef>)]
    pub values: Vec<Symbol>,
}

pub fn convert_parent_properties_to_device_properties(
    parent_properties: &[fdf::NodeProperties],
) -> Result<Vec<DeviceProperties>, zx_status_t> {
    if parent_properties.is_empty() {
        return Err(Status::INVALID_ARGS.into_raw());
    }
    parent_properties.iter().map(node_to_device_property).collect()
}

pub fn convert_parents_to_device_properties(
    parents: &[fdf::ParentSpec2],
) -> Option<Vec<DeviceProperties>> {
    if parents.is_empty() {
        return None;
    }
    parents.iter().map(|parent| node_to_device_property(&parent.properties).ok()).collect()
}

pub fn find_composite_driver_match<'a>(
    parents: &'a Vec<fdf::ParentSpec2>,
    composite_drivers: &Vec<&ResolvedDriver>,
) -> Option<fdf::CompositeDriverMatch> {
    if composite_drivers.is_empty() {
        return None;
    }
    let parent_properties = convert_parents_to_device_properties(parents)?;
    for composite_driver in composite_drivers {
        let matched_composite =
            match_composite_device_properties(composite_driver, &parent_properties);
        if let Ok(Some(matched_composite)) = matched_composite {
            return Some(matched_composite);
        }
    }
    None
}

fn device_properties_match_composite_driver(
    props: &DeviceProperties,
    bind_rules_node: &Vec<u8>,
    symbol_table: &HashMap<u32, String>,
    expected_parent_name: &str,
) -> bool {
    if let Some(Symbol::StringValue(val)) =
        props.get(&PropertyKeyRef::StringKey("fuchsia.NAME") as &dyn PropertyKeyLookup)
        && val != expected_parent_name
    {
        return false;
    }
    match_bind(MatchBindData { symbol_table, instructions: bind_rules_node }, props)
        .unwrap_or(false)
}

#[cfg(test)]
pub fn node_matches_composite_driver(
    node: &fdf::ParentSpec2,
    bind_rules_node: &Vec<u8>,
    symbol_table: &HashMap<u32, String>,
    expected_parent_name: &str,
) -> bool {
    match node_to_device_property(&node.properties) {
        Err(_) => false,
        Ok(props) => device_properties_match_composite_driver(
            &props,
            bind_rules_node,
            symbol_table,
            expected_parent_name,
        ),
    }
}

pub fn convert_fidl_to_bind_rules(
    fidl_bind_rules: &Vec<fdf::BindRule2>,
) -> Result<BindRules, zx_status_t> {
    if fidl_bind_rules.is_empty() {
        return Err(Status::INVALID_ARGS.into_raw());
    }

    let mut bind_rules = BTreeMap::new();
    for fidl_rule in fidl_bind_rules {
        let key = PropertyKey::StringKey(fidl_rule.key.clone());

        // Check if the properties contain duplicate keys.
        let btree_map::Entry::Vacant(entry) = bind_rules.entry(key) else {
            return Err(Status::INVALID_ARGS.into_raw());
        };

        let first_val = fidl_rule.values.first().ok_or_else(|| Status::INVALID_ARGS.into_raw())?;
        let values = fidl_rule
            .values
            .iter()
            .map(|val| {
                // Check that the properties are all the same type.
                if std::mem::discriminant(first_val) != std::mem::discriminant(val) {
                    return Err(Status::INVALID_ARGS.into_raw());
                }
                node_property_to_symbol(val)
            })
            .collect::<Result<Vec<Symbol>, zx_status_t>>()?;

        entry.insert(BindRuleCondition { condition: fidl_rule.condition, values });
    }
    Ok(bind_rules)
}

pub fn node_property_to_symbol(value: &fdf::NodePropertyValue) -> Result<Symbol, zx_status_t> {
    match value {
        fdf::NodePropertyValue::IntValue(i) => Ok(bind::compiler::Symbol::NumberValue((*i).into())),
        fdf::NodePropertyValue::StringValue(s) => {
            Ok(bind::compiler::Symbol::StringValue(s.clone()))
        }
        fdf::NodePropertyValue::EnumValue(s) => Ok(bind::compiler::Symbol::EnumValue(s.clone())),
        fdf::NodePropertyValue::BoolValue(b) => Ok(bind::compiler::Symbol::BoolValue(*b)),
        _ => Err(Status::INVALID_ARGS.into_raw()),
    }
}

pub fn get_driver_url(composite: &fdf::CompositeDriverMatch) -> String {
    return composite
        .composite_driver
        .as_ref()
        .and_then(|driver| driver.driver_info.as_ref())
        .and_then(|driver_info| driver_info.url.clone())
        .unwrap_or_else(|| "".to_string());
}

pub fn match_node(bind_rules: &BindRules, device_properties: &DeviceProperties) -> bool {
    for (key, node_prop_values) in bind_rules.iter() {
        let dev_prop_contains_value = match device_properties.get(key) {
            Some(val) => node_prop_values.values.contains(val),
            None => {
                // If the properties don't contain the key, try to convert it to a deprecated
                // key and check the properties with it.
                let deprecated_val = match key {
                    PropertyKey::NumberKey(int_key) => {
                        get_deprecated_key_identifier_str(*int_key as u32).and_then(|dep_key| {
                            device_properties
                                .get(&PropertyKeyRef::StringKey(dep_key) as &dyn PropertyKeyLookup)
                        })
                    }
                    PropertyKey::StringKey(str_key) => {
                        get_deprecated_key_value(str_key).and_then(|dep_key| {
                            device_properties.get(&PropertyKeyRef::NumberKey(dep_key as u64)
                                as &dyn PropertyKeyLookup)
                        })
                    }
                };
                deprecated_val.is_some_and(|val| node_prop_values.values.contains(val))
            }
        };

        let evaluate_condition = match node_prop_values.condition {
            fdf::Condition::Accept => {
                // If the node property accepts a false boolean value and the property is
                // missing from the device properties, then we should evaluate the condition
                // as true.
                dev_prop_contains_value
                    || node_prop_values.values.contains(&Symbol::BoolValue(false))
            }
            fdf::Condition::Reject => !dev_prop_contains_value,
            fdf::Condition::Unknown => {
                log::error!("Invalid condition type in bind rules.");
                return false;
            }
        };

        if !evaluate_condition {
            return false;
        }
    }

    true
}

pub fn match_composite_properties<'a>(
    composite_driver: &'a ResolvedDriver,
    parents: &'a Vec<fdf::ParentSpec2>,
) -> Result<Option<fdf::CompositeDriverMatch>, i32> {
    // The spec must have at least 1 node to match a composite driver.
    if parents.is_empty() {
        return Ok(None);
    }

    let composite = get_composite_rules_from_composite_driver(composite_driver)?;

    // The composite driver bind rules should have a total node count of more than or equal to the
    // total node count of the spec, and the spec must have enough nodes for all required parents.
    if parents.len() < composite.additional_parents.len() + 1
        || composite.optional_parents.len() + composite.additional_parents.len() + 1 < parents.len()
    {
        return Ok(None);
    }

    let Some(parent_properties) = convert_parents_to_device_properties(parents) else {
        return Ok(None);
    };

    match_composite_device_properties(composite_driver, &parent_properties)
}

#[derive(Clone, Copy)]
enum NonPrimaryParent {
    Additional(usize),
    Optional(usize),
}

enum NonPrimaryMatchOutcome<'a> {
    NoMatch,
    Unique(NonPrimaryParent, &'a str),
    Ambiguous(&'a str, &'a str),
}

#[cfg_attr(test, derive(Clone, Copy, Debug, PartialEq, Eq))]
enum CompositeAmbiguity<'a> {
    MultiplePrimary { first_index: usize, second_index: usize, primary_name: &'a str },
    PrimaryAndNonPrimary { spec_index: usize, primary_name: &'a str, non_primary_name: &'a str },
    SpecMatchesMultipleNonPrimary { spec_index: usize, first_name: &'a str, second_name: &'a str },
    MultipleSpecsMatchParent { kind_label: &'static str, parent_name: &'a str },
}

#[cfg_attr(test, derive(Debug, PartialEq))]
enum CompositeMatchEvaluation<'a> {
    Matched(fdf::CompositeDriverMatch),
    NoMatch,
    Ambiguous(CompositeAmbiguity<'a>),
}

fn log_composite_ambiguity(driver_url: &str, ambiguity: CompositeAmbiguity<'_>) {
    match ambiguity {
        CompositeAmbiguity::MultiplePrimary { first_index, second_index, primary_name } => {
            log::warn!(
                "Composite driver '{}' failed to match spec: multiple spec parents ({} and {}) match primary parent '{}'",
                driver_url,
                first_index,
                second_index,
                primary_name,
            );
        }
        CompositeAmbiguity::PrimaryAndNonPrimary { spec_index, primary_name, non_primary_name } => {
            log::warn!(
                "Composite driver '{}' failed to match spec: spec parent {} ambiguously matches both primary parent '{}' and '{}'",
                driver_url,
                spec_index,
                primary_name,
                non_primary_name,
            );
        }
        CompositeAmbiguity::SpecMatchesMultipleNonPrimary {
            spec_index,
            first_name,
            second_name,
        } => {
            log::warn!(
                "Composite driver '{}' failed to match spec: spec parent {} ambiguously matches multiple driver parents ('{}' and '{}')",
                driver_url,
                spec_index,
                first_name,
                second_name,
            );
        }
        CompositeAmbiguity::MultipleSpecsMatchParent { kind_label, parent_name } => {
            log::warn!(
                "Composite driver '{}' failed to match spec: multiple spec parents match {} parent '{}'",
                driver_url,
                kind_label,
                parent_name,
            );
        }
    }
}

/// Marks every additional parent rule matched by `parent_properties` in `matched_additional`.
///
/// Called only after a spec parent matches multiple non-primary rules so we still know whether all
/// required `additional_parents` were matched before deciding whether to emit an ambiguity warning.
fn mark_matched_additional(
    parent_properties: &DeviceProperties,
    composite: &DecodedCompositeBindRules,
    matched_additional: &mut [bool],
) {
    for (index, parent) in composite.additional_parents.iter().enumerate() {
        if matched_additional[index] {
            continue;
        }
        let name = composite.symbol_table[&parent.name_id].as_str();
        if device_properties_match_composite_driver(
            parent_properties,
            &parent.instructions,
            &composite.symbol_table,
            name,
        ) {
            matched_additional[index] = true;
        }
    }
}

/// Evaluates `parent_properties` against every additional and optional parent of `composite`.
///
/// Checking all candidates rather than stopping on the first match prevents order-dependent role
/// assignment when a spec parent's properties match more than one driver parent rule.
fn find_unique_non_primary_match<'a>(
    parent_properties: &DeviceProperties,
    composite: &'a DecodedCompositeBindRules,
) -> NonPrimaryMatchOutcome<'a> {
    let mut matched: Option<(NonPrimaryParent, &'a str)> = None;
    let candidates = composite
        .additional_parents
        .iter()
        .enumerate()
        .map(|(index, parent)| (NonPrimaryParent::Additional(index), parent))
        .chain(
            composite
                .optional_parents
                .iter()
                .enumerate()
                .map(|(index, parent)| (NonPrimaryParent::Optional(index), parent)),
        );

    for (role, parent) in candidates {
        let name = composite.symbol_table[&parent.name_id].as_str();
        if !device_properties_match_composite_driver(
            parent_properties,
            &parent.instructions,
            &composite.symbol_table,
            name,
        ) {
            continue;
        }
        if let Some((_, previous_name)) = matched {
            return NonPrimaryMatchOutcome::Ambiguous(previous_name, name);
        }
        matched = Some((role, name));
    }

    match matched {
        Some((role, name)) => NonPrimaryMatchOutcome::Unique(role, name),
        None => NonPrimaryMatchOutcome::NoMatch,
    }
}

fn evaluate_composite_device_properties<'a>(
    composite_driver: &'a ResolvedDriver,
    parent_properties: &[DeviceProperties],
) -> Result<CompositeMatchEvaluation<'a>, i32> {
    // The spec must have at least 1 node to match a composite driver.
    if parent_properties.is_empty() {
        return Ok(CompositeMatchEvaluation::NoMatch);
    }

    let composite = get_composite_rules_from_composite_driver(composite_driver)?;

    // The composite driver bind rules should have a total node count of more than or equal to the
    // total node count of the spec. This is to account for optional nodes in the
    // composite driver bind rules.
    if parent_properties.len() < composite.additional_parents.len() + 1
        || composite.optional_parents.len() + composite.additional_parents.len() + 1
            < parent_properties.len()
    {
        return Ok(CompositeMatchEvaluation::NoMatch);
    }

    // First scan all spec parents against the primary node rule. Defer logging any primary
    // ambiguity until we confirm the spec is not a structural non-match (for instance, missing
    // required additional parents or having an unmatched spec parent).
    let mut primary_parent_index: Option<usize> = None;
    let mut ambiguity: Option<CompositeAmbiguity<'_>> = None;
    let primary_name = composite.symbol_table[&composite.primary_parent.name_id].as_str();
    for (spec_index, properties) in parent_properties.iter().enumerate() {
        if device_properties_match_composite_driver(
            properties,
            &composite.primary_parent.instructions,
            &composite.symbol_table,
            primary_name,
        ) {
            if let Some(first_index) = primary_parent_index {
                ambiguity.get_or_insert(CompositeAmbiguity::MultiplePrimary {
                    first_index,
                    second_index: spec_index,
                    primary_name,
                });
            } else {
                primary_parent_index = Some(spec_index);
            }
        }
    }

    let Some(primary_parent_index) = primary_parent_index else {
        return Ok(CompositeMatchEvaluation::NoMatch);
    };

    // Require an injective (one-to-one) unambiguous match between spec parents and composite
    // driver parents across primary, additional, and optional parents.
    let mut matched_additional = vec![false; composite.additional_parents.len()];
    let mut matched_optional = vec![false; composite.optional_parents.len()];
    let has_multiple_primary = ambiguity.is_some();

    let mut parent_names =
        if ambiguity.is_none() { Vec::with_capacity(parent_properties.len()) } else { Vec::new() };

    for (spec_index, properties) in parent_properties.iter().enumerate() {
        let non_primary = find_unique_non_primary_match(properties, composite);
        if spec_index == primary_parent_index {
            match non_primary {
                NonPrimaryMatchOutcome::NoMatch => {}
                NonPrimaryMatchOutcome::Unique(role, name) => {
                    ambiguity.get_or_insert(CompositeAmbiguity::PrimaryAndNonPrimary {
                        spec_index,
                        primary_name,
                        non_primary_name: name,
                    });
                    if let NonPrimaryParent::Additional(index) = role {
                        matched_additional[index] = true;
                    }
                }
                NonPrimaryMatchOutcome::Ambiguous(first_name, second_name) => {
                    ambiguity.get_or_insert(CompositeAmbiguity::SpecMatchesMultipleNonPrimary {
                        spec_index,
                        first_name,
                        second_name,
                    });
                    mark_matched_additional(properties, composite, &mut matched_additional);
                }
            }
            if ambiguity.is_none() {
                parent_names.push(primary_name);
            }
            continue;
        }

        let (role, matched_name) = match non_primary {
            NonPrimaryMatchOutcome::Unique(role, name) => (role, name),
            NonPrimaryMatchOutcome::NoMatch => {
                if has_multiple_primary
                    && device_properties_match_composite_driver(
                        properties,
                        &composite.primary_parent.instructions,
                        &composite.symbol_table,
                        primary_name,
                    )
                {
                    continue;
                }
                return Ok(CompositeMatchEvaluation::NoMatch);
            }
            NonPrimaryMatchOutcome::Ambiguous(first_name, second_name) => {
                ambiguity.get_or_insert(CompositeAmbiguity::SpecMatchesMultipleNonPrimary {
                    spec_index,
                    first_name,
                    second_name,
                });
                mark_matched_additional(properties, composite, &mut matched_additional);
                continue;
            }
        };

        let (already_matched, kind_label) = match role {
            NonPrimaryParent::Additional(index) => (&mut matched_additional[index], "additional"),
            NonPrimaryParent::Optional(index) => (&mut matched_optional[index], "optional"),
        };
        if *already_matched {
            ambiguity.get_or_insert(CompositeAmbiguity::MultipleSpecsMatchParent {
                kind_label,
                parent_name: matched_name,
            });
        } else {
            *already_matched = true;
        }

        if ambiguity.is_none() {
            parent_names.push(matched_name);
        }
    }

    // If any required additional node in the bind rules was never matched, this is a structural
    // non-match rather than an ambiguity.
    if !matched_additional.iter().all(|&matched| matched) {
        return Ok(CompositeMatchEvaluation::NoMatch);
    }

    if let Some(ambiguity) = ambiguity {
        return Ok(CompositeMatchEvaluation::Ambiguous(ambiguity));
    }

    let parent_names = parent_names.into_iter().map(str::to_string).collect();
    let driver = fdf::CompositeDriverInfo {
        composite_name: Some(composite.symbol_table[&composite.device_name_id].clone()),
        driver_info: Some(composite_driver.create_driver_info(false)),
        ..Default::default()
    };
    Ok(CompositeMatchEvaluation::Matched(fdf::CompositeDriverMatch {
        composite_driver: Some(driver),
        parent_names: Some(parent_names),
        primary_parent_index: Some(primary_parent_index as u32),
        ..Default::default()
    }))
}

pub fn match_composite_device_properties(
    composite_driver: &ResolvedDriver,
    parent_properties: &[DeviceProperties],
) -> Result<Option<fdf::CompositeDriverMatch>, i32> {
    match evaluate_composite_device_properties(composite_driver, parent_properties)? {
        CompositeMatchEvaluation::Matched(matched) => Ok(Some(matched)),
        CompositeMatchEvaluation::NoMatch => Ok(None),
        CompositeMatchEvaluation::Ambiguous(ambiguity) => {
            log_composite_ambiguity(composite_driver.component_url.as_str(), ambiguity);
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_LIBRARIES: [&str; 2] = [
        "library fuchsia;\nstring NAME;\n",
        "library test;\nuint PRIMARY;\nuint ADD_A;\nuint ADD_B;\nuint OPT_A;\nuint OPT_B;\nstring ROLE;\n",
    ];

    fn make_composite_driver(rules: &str) -> ResolvedDriver {
        let libs: Vec<String> = TEST_LIBRARIES.iter().map(|s| (*s).to_string()).collect();
        let bytecode = bind::compiler::compile(rules, &libs, false, false, true, false)
            .unwrap()
            .encode_to_bytecode()
            .unwrap();
        let bind_rules =
            bind::interpreter::decode_bind_rules::DecodedRules::new(bytecode.clone()).unwrap();
        ResolvedDriver {
            component_url: cm_types::Url::new("fuchsia-boot:///driver#meta/driver.cm").unwrap(),
            bind_rules,
            bind_bytecode: bytecode,
            colocate: false,
            device_categories: vec![],
            fallback: false,
            package_type: crate::resolved_driver::DriverPackageType::Boot,
            package_hash: None,
            is_dfv2: Some(true),
            disabled: false,
        }
    }

    fn int_prop(key: &str, value: u32) -> fdf::NodeProperty2 {
        fdf::NodeProperty2 { key: key.to_string(), value: fdf::NodePropertyValue::IntValue(value) }
    }

    fn str_prop(key: &str, value: &str) -> fdf::NodeProperty2 {
        fdf::NodeProperty2 {
            key: key.to_string(),
            value: fdf::NodePropertyValue::StringValue(value.to_string()),
        }
    }

    fn parent_spec(properties: Vec<fdf::NodeProperty2>) -> fdf::ParentSpec2 {
        fdf::ParentSpec2 { bind_rules: vec![], properties }
    }

    fn evaluate_spec_match<'a>(
        driver: &'a ResolvedDriver,
        parents: &[fdf::ParentSpec2],
    ) -> CompositeMatchEvaluation<'a> {
        let parent_properties = convert_parents_to_device_properties(parents).unwrap();
        evaluate_composite_device_properties(driver, &parent_properties).unwrap()
    }

    #[fuchsia::test]
    fn test_node_matches_composite_driver_matching_name() {
        let parent = fdf::ParentSpec2 {
            bind_rules: vec![],
            properties: vec![fdf::NodeProperty2 {
                key: "fuchsia.NAME".to_string(),
                value: fdf::NodePropertyValue::StringValue("my_parent".to_string()),
            }],
        };
        assert!(node_matches_composite_driver(&parent, &vec![], &HashMap::new(), "my_parent"));
    }

    #[fuchsia::test]
    fn test_node_matches_composite_driver_mismatched_name() {
        let parent = fdf::ParentSpec2 {
            bind_rules: vec![],
            properties: vec![fdf::NodeProperty2 {
                key: "fuchsia.NAME".to_string(),
                value: fdf::NodePropertyValue::StringValue("wrong_parent".to_string()),
            }],
        };
        assert!(!node_matches_composite_driver(&parent, &vec![], &HashMap::new(), "my_parent"));
    }

    #[fuchsia::test]
    fn test_match_composite_properties_unambiguous_and_without_optional() {
        let driver = make_composite_driver(
            r#"
            composite test_composite;
            using test;

            primary parent "primary" {
                test.PRIMARY == 1;
            }
            parent "add_a" {
                test.ADD_A == 1;
            }
            parent "add_b" {
                test.ADD_B == 1;
            }
            optional parent "opt_a" {
                test.OPT_A == 1;
            }
            "#,
        );

        let with_optional = vec![
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_B", 1)]),
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
        ];
        let matched = match_composite_properties(&driver, &with_optional).unwrap().unwrap();
        assert_eq!(matched.primary_parent_index, Some(2));
        assert_eq!(
            matched.parent_names,
            Some(vec![
                "opt_a".to_string(),
                "add_b".to_string(),
                "primary".to_string(),
                "add_a".to_string(),
            ])
        );

        let without_optional = vec![
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_B", 1)]),
        ];
        let matched_no_opt =
            match_composite_properties(&driver, &without_optional).unwrap().unwrap();
        assert_eq!(matched_no_opt.primary_parent_index, Some(1));
        assert_eq!(
            matched_no_opt.parent_names,
            Some(vec!["add_a".to_string(), "primary".to_string(), "add_b".to_string()])
        );

        let missing_required = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver, &missing_required).unwrap(), None);
    }

    #[fuchsia::test]
    fn test_match_composite_properties_rejects_poc_superset_ambiguity() {
        let driver = make_composite_driver(
            r#"
            composite poc_composite;
            using test;

            primary parent "primary" {
                test.PRIMARY == 1;
            }
            parent "role_a" {
                test.ADD_A == 1;
            }
            parent "role_b" {
                test.ADD_B == 1;
            }
            "#,
        );

        let ambiguous_both = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1), int_prop("test.ADD_B", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1), int_prop("test.ADD_B", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver, &ambiguous_both).unwrap(), None);

        // Even when a unique bipartite matching exists, a spec parent matching multiple driver
        // parents must be rejected regardless of parent ordering.
        let ambiguous_forward = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1), int_prop("test.ADD_B", 1)]),
            parent_spec(vec![int_prop("test.ADD_B", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver, &ambiguous_forward).unwrap(), None);

        let ambiguous_reverse = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_B", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1), int_prop("test.ADD_B", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver, &ambiguous_reverse).unwrap(), None);
    }

    #[fuchsia::test]
    fn test_match_composite_properties_rejects_additional_and_optional_overlap() {
        let driver_add_opt = make_composite_driver(
            r#"
            composite add_opt_composite;
            using test;

            primary parent "primary" {
                test.PRIMARY == 1;
            }
            parent "add_a" {
                test.ADD_A == 1;
            }
            optional parent "opt_a" {
                test.OPT_A == 1;
            }
            "#,
        );

        let single_ambiguous = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1), int_prop("test.OPT_A", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver_add_opt, &single_ambiguous).unwrap(), None);

        let overlap_with_opt = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1), int_prop("test.OPT_A", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver_add_opt, &overlap_with_opt).unwrap(), None);

        let overlap_reversed = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1), int_prop("test.OPT_A", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver_add_opt, &overlap_reversed).unwrap(), None);

        let driver_two_opts = make_composite_driver(
            r#"
            composite two_opts_composite;
            using test;

            primary parent "primary" {
                test.PRIMARY == 1;
            }
            optional parent "opt_a" {
                test.OPT_A == 1;
            }
            optional parent "opt_b" {
                test.OPT_B == 1;
            }
            "#,
        );
        let opt_overlap = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1), int_prop("test.OPT_B", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver_two_opts, &opt_overlap).unwrap(), None);

        let two_opts_overlap_second = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.OPT_B", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1), int_prop("test.OPT_B", 1)]),
        ];
        assert_eq!(
            match_composite_properties(&driver_two_opts, &two_opts_overlap_second).unwrap(),
            None
        );
    }

    #[fuchsia::test]
    fn test_match_composite_properties_rejects_primary_ambiguities() {
        let driver = make_composite_driver(
            r#"
            composite primary_ambig;
            using test;

            primary parent "primary" {
                test.PRIMARY == 1;
            }
            parent "add_a" {
                test.ADD_A == 1;
            }
            optional parent "opt_a" {
                test.OPT_A == 1;
            }
            "#,
        );

        let two_primaries = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver, &two_primaries).unwrap(), None);

        let primary_also_additional = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1), int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver, &primary_also_additional).unwrap(), None);

        let primary_also_optional = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1), int_prop("test.OPT_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver, &primary_also_optional).unwrap(), None);
    }

    #[fuchsia::test]
    fn test_match_composite_properties_rejects_many_specs_matching_one_driver_parent() {
        let driver_add = make_composite_driver(
            r#"
            composite many_to_one_add;
            using test;

            primary parent "primary" {
                test.PRIMARY == 1;
            }
            parent "add_a" {
                test.ADD_A == 1;
            }
            optional parent "opt_a" {
                test.OPT_A == 1;
            }
            "#,
        );
        let duplicate_add = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver_add, &duplicate_add).unwrap(), None);

        let driver_opts = make_composite_driver(
            r#"
            composite many_to_one_opt;
            using test;

            primary parent "primary" {
                test.PRIMARY == 1;
            }
            optional parent "opt_a" {
                test.OPT_A == 1;
            }
            optional parent "opt_b" {
                test.OPT_B == 1;
            }
            "#,
        );
        let duplicate_opt = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
        ];
        assert_eq!(match_composite_properties(&driver_opts, &duplicate_opt).unwrap(), None);
    }

    #[fuchsia::test]
    fn test_match_composite_properties_fuchsia_name_disambiguation_and_determinism() {
        let driver = make_composite_driver(
            r#"
            composite named_composite;
            using fuchsia;
            using test;

            primary parent "pdev" {
                test.PRIMARY == 1;
            }
            parent "gpio_a" {
                test.ROLE == "gpio";
            }
            parent "gpio_b" {
                test.ROLE == "gpio";
            }
            "#,
        );

        let without_names = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![str_prop("test.ROLE", "gpio")]),
            parent_spec(vec![str_prop("test.ROLE", "gpio")]),
        ];
        assert_eq!(match_composite_properties(&driver, &without_names).unwrap(), None);

        let with_names = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![str_prop("test.ROLE", "gpio"), str_prop("fuchsia.NAME", "gpio_b")]),
            parent_spec(vec![str_prop("test.ROLE", "gpio"), str_prop("fuchsia.NAME", "gpio_a")]),
        ];
        let first = match_composite_properties(&driver, &with_names).unwrap().unwrap();
        assert_eq!(first.primary_parent_index, Some(0));
        assert_eq!(
            first.parent_names,
            Some(vec!["pdev".to_string(), "gpio_b".to_string(), "gpio_a".to_string()])
        );
        for _ in 0..10 {
            assert_eq!(
                match_composite_properties(&driver, &with_names).unwrap(),
                Some(first.clone())
            );
        }
    }

    #[fuchsia::test]
    fn test_evaluate_composite_match_suppresses_ambiguity_on_structural_non_matches() {
        let driver = make_composite_driver(
            r#"
            composite deferred_warn_test;
            using test;

            primary parent "primary" {
                test.PRIMARY == 1;
            }
            parent "add_a" {
                test.ADD_A == 1;
            }
            parent "add_b" {
                test.ADD_B == 1;
            }
            optional parent "opt_a" {
                test.OPT_A == 1;
            }
            optional parent "opt_b" {
                test.OPT_B == 1;
            }
            "#,
        );

        // Multiple spec parents match primary, but required `add_a` and `add_b` are absent
        // (e.g. an unrelated driver with a broad primary rule evaluated against another spec).
        let multiple_primary_missing_required = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver, &multiple_primary_missing_required),
            CompositeMatchEvaluation::NoMatch
        );

        // Multiple spec parents match primary, required parents exist, but another spec parent
        // matches no driver parent at all.
        let multiple_primary_with_unmatched_spec = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_B", 1)]),
            parent_spec(vec![str_prop("test.ROLE", "unmatched")]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver, &multiple_primary_with_unmatched_spec),
            CompositeMatchEvaluation::NoMatch
        );

        // Spec parent 0 matches both primary and `add_a`, while `add_b` is absent.
        let primary_overlap_missing_required = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1), int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
            parent_spec(vec![int_prop("test.OPT_B", 1)]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver, &primary_overlap_missing_required),
            CompositeMatchEvaluation::NoMatch
        );

        // Spec parent 1 matches both `add_a` and `opt_a`, while spec parent 2 matches nothing.
        let multi_rule_with_unmatched_spec = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1), int_prop("test.OPT_A", 1)]),
            parent_spec(vec![str_prop("test.ROLE", "unmatched")]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver, &multi_rule_with_unmatched_spec),
            CompositeMatchEvaluation::NoMatch
        );

        // Spec parent 1 matches both `add_a` and `opt_a`, and spec parent 2 matches `add_a`,
        // leaving required `add_b` unmatched.
        let multi_rule_missing_required = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1), int_prop("test.OPT_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver, &multi_rule_missing_required),
            CompositeMatchEvaluation::NoMatch
        );

        // Multiple spec parents match `opt_a`, leaving required `add_b` unmatched.
        let duplicate_opt_missing_required = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver, &duplicate_opt_missing_required),
            CompositeMatchEvaluation::NoMatch
        );
    }

    #[fuchsia::test]
    fn test_evaluate_composite_match_reports_ambiguity_when_structurally_compatible() {
        let driver = make_composite_driver(
            r#"
            composite deferred_warn_compat;
            using test;

            primary parent "primary" {
                test.PRIMARY == 1;
            }
            parent "add_a" {
                test.ADD_A == 1;
            }
            parent "add_b" {
                test.ADD_B == 1;
            }
            optional parent "opt_a" {
                test.OPT_A == 1;
            }
            "#,
        );

        // All spec parents match >= 1 driver parent and every required additional parent matches
        // >= 1 spec parent, with multiple primary matches.
        let multiple_primary = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_B", 1)]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver, &multiple_primary),
            CompositeMatchEvaluation::Ambiguous(CompositeAmbiguity::MultiplePrimary {
                first_index: 0,
                second_index: 1,
                primary_name: "primary",
            })
        );

        // Secondary primary match also covers `add_a`, while `add_b` is covered by spec parent 2.
        let multiple_primary_covering_additional = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.PRIMARY", 1), int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_B", 1)]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver, &multiple_primary_covering_additional),
            CompositeMatchEvaluation::Ambiguous(CompositeAmbiguity::MultiplePrimary {
                first_index: 0,
                second_index: 1,
                primary_name: "primary",
            })
        );

        // Spec parent 1 matches `add_a`, `add_b`, and `opt_a`, while `add_a` and `add_b` are still
        // covered; `mark_matched_additional` must record `add_b` even after hitting `Ambiguous` on
        // the second match (`add_b`).
        let multi_rule_covering_all_additional = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![
                int_prop("test.ADD_A", 1),
                int_prop("test.ADD_B", 1),
                int_prop("test.OPT_A", 1),
            ]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver, &multi_rule_covering_all_additional),
            CompositeMatchEvaluation::Ambiguous(
                CompositeAmbiguity::SpecMatchesMultipleNonPrimary {
                    spec_index: 1,
                    first_name: "add_a",
                    second_name: "add_b",
                }
            )
        );

        // Spec parent 0 matches both `primary` and `add_a`, while `add_b` and `opt_a` match.
        let primary_and_non_primary = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1), int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_B", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver, &primary_and_non_primary),
            CompositeMatchEvaluation::Ambiguous(CompositeAmbiguity::PrimaryAndNonPrimary {
                spec_index: 0,
                primary_name: "primary",
                non_primary_name: "add_a",
            })
        );

        // Multiple spec parents match the same additional parent while all required parents match.
        let duplicate_additional = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_B", 1)]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver, &duplicate_additional),
            CompositeMatchEvaluation::Ambiguous(CompositeAmbiguity::MultipleSpecsMatchParent {
                kind_label: "additional",
                parent_name: "add_a",
            })
        );

        // Multiple spec parents match the same optional parent while all required parents match.
        let driver_add_two_opts = make_composite_driver(
            r#"
            composite deferred_warn_two_opts;
            using test;

            primary parent "primary" {
                test.PRIMARY == 1;
            }
            parent "add_a" {
                test.ADD_A == 1;
            }
            optional parent "opt_a" {
                test.OPT_A == 1;
            }
            optional parent "opt_b" {
                test.OPT_B == 1;
            }
            "#,
        );
        let duplicate_optional = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
            parent_spec(vec![int_prop("test.OPT_A", 1)]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver_add_two_opts, &duplicate_optional),
            CompositeMatchEvaluation::Ambiguous(CompositeAmbiguity::MultipleSpecsMatchParent {
                kind_label: "optional",
                parent_name: "opt_a",
            })
        );

        // Spec parent 1 matches 3 additional parents (`add_a`, `add_b`, `add_c`); `mark_matched_additional`
        // must still record `add_c` even though `find_unique_non_primary_match` returns on `add_b`.
        let driver_three_additional = make_composite_driver(
            r#"
            composite deferred_warn_three_add;
            using test;

            primary parent "primary" {
                test.PRIMARY == 1;
            }
            parent "add_a" {
                test.ADD_A == 1;
            }
            parent "add_b" {
                test.ADD_B == 1;
            }
            parent "add_c" {
                test.ROLE == "add_c";
            }
            "#,
        );
        let three_additional_ambig = vec![
            parent_spec(vec![int_prop("test.PRIMARY", 1)]),
            parent_spec(vec![
                int_prop("test.ADD_A", 1),
                int_prop("test.ADD_B", 1),
                str_prop("test.ROLE", "add_c"),
            ]),
            parent_spec(vec![int_prop("test.ADD_A", 1)]),
            parent_spec(vec![int_prop("test.ADD_B", 1)]),
        ];
        assert_eq!(
            evaluate_spec_match(&driver_three_additional, &three_additional_ambig),
            CompositeMatchEvaluation::Ambiguous(
                CompositeAmbiguity::SpecMatchesMultipleNonPrimary {
                    spec_index: 1,
                    first_name: "add_a",
                    second_name: "add_b",
                }
            )
        );
    }
}
