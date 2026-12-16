// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
//
// Validates the parsed TRF AST against compiled component manifest routing rules.

pub use crate::manifest::{ComponentManifest, ConfigType};
use crate::manifest::{derive_config_type, push_unique};
use crate::parser::{ConfigValue, ParsedAstResult};
use serde::{Deserialize, Serialize};

const INJECTABLE_UNIVERSE_MONIKER: &str = "IU";
const COMPONENT_UNDER_TEST_MONIKER: &str = "CUT";
const TEST_DRIVER_MONIKER: &str = "TD";

/// Maps a fully-qualified FIDL protocol name (e.g. `fuchsia.hardware_usb.Device`)
/// to its generated Rust crate name (`fidl_fuchsia_hardware_usb`) and short protocol name (`Device`).
pub fn fidl_protocol_to_rust_parts(fidl_protocol: &str) -> Option<(String, String)> {
    let dot_segments: Vec<&str> = fidl_protocol.split('.').collect();
    if dot_segments.len() < 2 {
        return None;
    }
    let crate_name = format!("fidl_{}", dot_segments[..dot_segments.len() - 1].join("_"));
    let protocol_short_name = dot_segments.last().unwrap().to_string();
    Some((crate_name, protocol_short_name))
}

fn find_matching_known_protocol(
    crate_segment: &str,
    protocol_short_name: &str,
    known_protocols: &[String],
) -> Option<String> {
    for known_protocol in known_protocols {
        if let Some((known_crate, known_short_name)) = fidl_protocol_to_rust_parts(known_protocol) {
            if known_crate == crate_segment && known_short_name == protocol_short_name {
                return Some(known_protocol.clone());
            }
        }
    }
    None
}

/// Resolves a Rust FIDL marker path (e.g. `fidl_fuchsia_hardware_usb::DeviceMarker`) back to its
/// canonical FIDL protocol string (`fuchsia.hardware_usb.Device`).
///
/// First checks `known_protocols` (from the component manifest and mock declarations) so that
/// FIDL library names containing underscores are preserved accurately, before falling back to
/// replacing `_` with `.`.
pub fn resolve_rust_marker_to_fidl(rust_marker: &str, known_protocols: &[String]) -> String {
    let trimmed_marker = rust_marker.trim_start_matches("::");
    let path_segments: Vec<&str> = trimmed_marker.split("::").collect();
    if path_segments.len() >= 2 {
        let crate_segment = path_segments[path_segments.len() - 2];
        let marker_segment = path_segments[path_segments.len() - 1];
        if let Some(protocol_short_name) = marker_segment.strip_suffix("Marker") {
            if let Some(matched_protocol) =
                find_matching_known_protocol(crate_segment, protocol_short_name, known_protocols)
            {
                return matched_protocol;
            }
            if let Some(library_suffix) = crate_segment.strip_prefix("fidl_") {
                return format!("{}.{}", library_suffix.replace('_', "."), protocol_short_name);
            }
        }
    }
    rust_marker.to_string()
}

/// Capability route automatically inferred between components in the TRF topology.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityRoute {
    pub protocol: String,
    pub source: String,
    pub target: String,
}

/// Collection of automatically inferred capability routes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AutoRoutes {
    pub routes: Vec<CapabilityRoute>,
}

/// Linting error or warning encountered during manifest validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LintError {
    UnknownConfigKey {
        key: String,
        suggestion: Option<String>,
        function_name: String,
    },
    ConfigTypeMismatch {
        key: String,
        expected: ConfigType,
        actual: ConfigType,
        function_name: String,
    },
    ConfigValueOutOfRange {
        key: String,
        expected: ConfigType,
        value: String,
        function_name: String,
    },
    UnmatchedMockProtocol {
        protocol: String,
        struct_name: String,
    },
}

impl std::fmt::Display for LintError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LintError::UnknownConfigKey { key, suggestion, function_name } => {
                if let Some(suggested_key) = suggestion {
                    write!(
                        formatter,
                        "Unknown config key '{key}' in test function '{function_name}'. Did you mean '{suggested_key}'?"
                    )
                } else {
                    write!(
                        formatter,
                        "Unknown config key '{key}' in test function '{function_name}'."
                    )
                }
            }
            LintError::ConfigTypeMismatch { key, expected, actual, function_name } => {
                write!(
                    formatter,
                    "Config type mismatch for key '{key}' in test function '{function_name}': expected {expected:?}, got {actual:?}."
                )
            }
            LintError::ConfigValueOutOfRange { key, expected, value, function_name } => {
                write!(
                    formatter,
                    "Config value '{value}' is out of range for key '{key}' (expected {expected:?}) in test function '{function_name}'."
                )
            }
            LintError::UnmatchedMockProtocol { protocol, struct_name } => {
                write!(
                    formatter,
                    "Mock struct '{struct_name}' targets protocol '{protocol}', but this protocol is not in the tested component's used protocols."
                )
            }
        }
    }
}

impl std::error::Error for LintError {}

/// Calculates the Levenshtein edit distance between two string slices.
fn calculate_levenshtein_distance(string_a: &str, string_b: &str) -> usize {
    let chars_a: Vec<char> = string_a.chars().collect();
    let chars_b: Vec<char> = string_b.chars().collect();
    let length_a = chars_a.len();
    let length_b = chars_b.len();

    let mut distance_matrix = vec![vec![0usize; length_b + 1]; length_a + 1];

    for index_a in 0..=length_a {
        distance_matrix[index_a][0] = index_a;
    }
    for index_b in 0..=length_b {
        distance_matrix[0][index_b] = index_b;
    }

    for index_a in 1..=length_a {
        for index_b in 1..=length_b {
            let substitution_cost =
                if chars_a[index_a - 1] == chars_b[index_b - 1] { 0 } else { 1 };
            distance_matrix[index_a][index_b] = (distance_matrix[index_a - 1][index_b] + 1)
                .min(distance_matrix[index_a][index_b - 1] + 1)
                .min(distance_matrix[index_a - 1][index_b - 1] + substitution_cost);
        }
    }

    distance_matrix[length_a][length_b]
}

/// Finds the closest matching key in valid keys for a given unknown key to provide a helpful suggestion.
fn find_closest_config_key_suggestion<'a>(
    unknown_key: &str,
    valid_keys: impl Iterator<Item = &'a String>,
) -> Option<String> {
    let mut closest_match: Option<(&'a String, usize)> = None;

    for valid_key in valid_keys {
        let distance = calculate_levenshtein_distance(unknown_key, valid_key);
        let is_prefix_or_suffix =
            valid_key.starts_with(unknown_key) || unknown_key.starts_with(valid_key);
        let maximum_allowed_distance = (unknown_key.len() / 2).max(3);

        if distance <= maximum_allowed_distance || is_prefix_or_suffix {
            if let Some((_, minimum_distance)) = closest_match {
                if distance < minimum_distance {
                    closest_match = Some((valid_key, distance));
                }
            } else {
                closest_match = Some((valid_key, distance));
            }
        }
    }

    closest_match.map(|(key, _)| key.clone())
}

/// Checks if a config override failure is specifically caused by an integer literal
/// (or integer vector element) falling outside the bounds of `expected_type`.
fn find_out_of_range_integer(
    expected_type: &ConfigType,
    config_value: &ConfigValue,
) -> Option<String> {
    match (expected_type, config_value) {
        (scalar_type, ConfigValue::Integer(integer_value))
            if scalar_type.is_integer_scalar() && !scalar_type.matches_value(config_value) =>
        {
            Some(integer_value.to_string())
        }
        (ConfigType::VectorOf(element_type), ConfigValue::Vector(elements))
            if element_type.is_integer_scalar()
                && elements.iter().all(|element| matches!(element, ConfigValue::Integer(_))) =>
        {
            elements.iter().find_map(|element| match element {
                ConfigValue::Integer(integer_value) if !element_type.matches_value(element) => {
                    Some(integer_value.to_string())
                }
                _ => None,
            })
        }
        _ => None,
    }
}

fn build_config_mismatch_or_range_error(
    function_name: &str,
    config_override: &crate::parser::ConfigOverride,
    expected_config_type: &ConfigType,
) -> LintError {
    if let Some(out_of_range_value) =
        find_out_of_range_integer(expected_config_type, &config_override.value)
    {
        LintError::ConfigValueOutOfRange {
            key: config_override.key.clone(),
            expected: expected_config_type.clone(),
            value: out_of_range_value,
            function_name: function_name.to_string(),
        }
    } else {
        LintError::ConfigTypeMismatch {
            key: config_override.key.clone(),
            expected: expected_config_type.clone(),
            actual: derive_config_type(&config_override.value),
            function_name: function_name.to_string(),
        }
    }
}

/// Validates a single `ConfigOverride` against the manifest's `config_schema`.
fn validate_single_config_override(
    function_name: &str,
    config_override: &crate::parser::ConfigOverride,
    manifest: &ComponentManifest,
) -> Option<LintError> {
    match manifest.config_schema.get(&config_override.key) {
        None => {
            let suggestion = find_closest_config_key_suggestion(
                &config_override.key,
                manifest.config_schema.keys(),
            );
            Some(LintError::UnknownConfigKey {
                key: config_override.key.clone(),
                suggestion,
                function_name: function_name.to_string(),
            })
        }
        Some(expected_config_type) => {
            if expected_config_type.matches_value(&config_override.value) {
                None
            } else {
                Some(build_config_mismatch_or_range_error(
                    function_name,
                    config_override,
                    expected_config_type,
                ))
            }
        }
    }
}

/// Compares parsed test functions against a Component Manifest to validate config overrides.
fn validate_config_overrides(
    ast: &ParsedAstResult,
    manifest: &ComponentManifest,
    lint_errors: &mut Vec<LintError>,
) {
    for test_function in &ast.test_functions {
        for config_override in &test_function.config_overrides {
            if let Some(lint_error) = validate_single_config_override(
                &test_function.function_name,
                config_override,
                manifest,
            ) {
                lint_errors.push(lint_error);
            }
        }
    }
}

/// Matches the declared TRF mocks against the Component Manifest's used protocols.
fn validate_mocked_protocols(
    ast: &ParsedAstResult,
    manifest: &ComponentManifest,
    lint_errors: &mut Vec<LintError>,
) {
    let known_protocols = collect_known_protocols(ast, Some(manifest));
    for mock_declaration in &ast.mock_declarations {
        let resolved_protocol =
            resolve_rust_marker_to_fidl(&mock_declaration.protocol, &known_protocols);
        if !manifest.used_protocols.iter().any(|used_protocol| {
            used_protocol == &mock_declaration.protocol || used_protocol == &resolved_protocol
        }) {
            lint_errors.push(LintError::UnmatchedMockProtocol {
                protocol: mock_declaration.protocol.clone(),
                struct_name: mock_declaration.struct_name.clone(),
            });
        }
    }
}

/// Collects all known canonical FIDL protocol names from the manifest and mock declarations.
pub fn collect_known_protocols(
    ast: &ParsedAstResult,
    manifest: Option<&ComponentManifest>,
) -> Vec<String> {
    let mut known_protocols = Vec::new();
    if let Some(manifest) = manifest {
        for exposed_protocol in &manifest.exposed_protocols {
            push_unique(&mut known_protocols, exposed_protocol);
        }
        for used_protocol in &manifest.used_protocols {
            push_unique(&mut known_protocols, used_protocol);
        }
    }
    for mock_declaration in &ast.mock_declarations {
        push_unique(&mut known_protocols, &mock_declaration.protocol);
    }
    known_protocols
}

/// Returns the fallback protocols when the manifest doesn't specify any exposed protocols.
fn get_fallback_protocols(
    ast: &ParsedAstResult,
    manifest: Option<&ComponentManifest>,
) -> Vec<String> {
    let known_protocols = collect_known_protocols(ast, manifest);
    let mut fallback_protocols = Vec::new();
    for protocol_connection in &ast.protocol_connections {
        let resolved_protocol = resolve_rust_marker_to_fidl(protocol_connection, &known_protocols);
        push_unique(&mut fallback_protocols, &resolved_protocol);
    }
    fallback_protocols
}

fn infer_mock_capability_routes(ast: &ParsedAstResult) -> Vec<CapabilityRoute> {
    let mut mock_routes = Vec::new();
    for mock_declaration in &ast.mock_declarations {
        let route = CapabilityRoute {
            protocol: mock_declaration.protocol.clone(),
            source: INJECTABLE_UNIVERSE_MONIKER.to_string(),
            target: COMPONENT_UNDER_TEST_MONIKER.to_string(),
        };
        if !mock_routes.contains(&route) {
            mock_routes.push(route);
        }
    }
    mock_routes
}

fn collect_exposed_protocols_to_route(
    ast: &ParsedAstResult,
    manifest: Option<&ComponentManifest>,
) -> Vec<String> {
    let mut exposed_protocols_to_route = Vec::new();
    if let Some(manifest) = manifest {
        for exposed_protocol in &manifest.exposed_protocols {
            push_unique(&mut exposed_protocols_to_route, exposed_protocol);
        }
    }
    if manifest.is_none_or(|manifest| manifest.exposed_protocols.is_empty()) {
        let known_protocols = collect_known_protocols(ast, manifest);
        for fallback_protocol in get_fallback_protocols(ast, manifest) {
            let is_framework_protocol = matches!(
                fallback_protocol.as_str(),
                "fuchsia.sys2.LifecycleController"
                    | "fuchsia.sys2.RealmQuery"
                    | "fuchsia.trf.factory.Factory"
            );
            let is_mocked_protocol = ast.mock_declarations.iter().any(|mock_decl| {
                mock_decl.protocol == fallback_protocol
                    || resolve_rust_marker_to_fidl(&mock_decl.protocol, &known_protocols)
                        == fallback_protocol
            });
            if !is_framework_protocol && !is_mocked_protocol {
                push_unique(&mut exposed_protocols_to_route, &fallback_protocol);
            }
        }
    }
    exposed_protocols_to_route
}

/// Evaluates verified configurations and infers the necessary dependency graph capability paths.
fn infer_capability_routes(
    ast: &ParsedAstResult,
    manifest: Option<&ComponentManifest>,
) -> AutoRoutes {
    let mut inferred_routes = infer_mock_capability_routes(ast);
    for exposed_protocol in collect_exposed_protocols_to_route(ast, manifest) {
        let route = CapabilityRoute {
            protocol: exposed_protocol,
            source: COMPONENT_UNDER_TEST_MONIKER.to_string(),
            target: TEST_DRIVER_MONIKER.to_string(),
        };
        if !inferred_routes.contains(&route) {
            inferred_routes.push(route);
        }
    }
    AutoRoutes { routes: inferred_routes }
}

/// Validates parsed AST test annotations against a tested component's `.cml` or compiled `.cm`
/// manifest.
///
/// Returns auto-inferred capability routes on success, or a list of lint errors/warnings on
/// failure.
pub fn check_consistency(
    ast: &ParsedAstResult,
    manifest: Option<&ComponentManifest>,
) -> Result<AutoRoutes, Vec<LintError>> {
    let mut lint_errors = Vec::new();

    if let Some(manifest) = manifest {
        validate_config_overrides(ast, manifest, &mut lint_errors);
        validate_mocked_protocols(ast, manifest, &mut lint_errors);
    }

    if !lint_errors.is_empty() {
        return Err(lint_errors);
    }

    Ok(infer_capability_routes(ast, manifest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{ConfigOverride, MockDeclaration, TestFunction};
    use std::collections::HashMap;

    #[test]
    fn test_lint_config_valid_keys_and_types_passes() {
        let mut config_schema = HashMap::new();
        config_schema.insert("enable_feature".to_string(), ConfigType::Boolean);
        config_schema.insert("max_threads".to_string(), ConfigType::Int64);
        config_schema.insert("log_prefix".to_string(), ConfigType::String);
        config_schema.insert("allowed_ports".to_string(), ConfigType::Vector);

        let manifest = ComponentManifest {
            config_schema,
            used_protocols: vec!["fuchsia.logger.LogSink".to_string()],
            exposed_protocols: vec!["fuchsia.example.Echo".to_string()],
            ..Default::default()
        };

        let ast = ParsedAstResult {
            mock_declarations: vec![MockDeclaration {
                struct_name: "MockLogger".to_string(),
                protocol: "fuchsia.logger.LogSink".to_string(),
                has_control_impl: false,
                control_methods: vec![],
            }],
            test_functions: vec![TestFunction {
                function_name: "test_valid_config".to_string(),
                config_overrides: vec![
                    ConfigOverride {
                        key: "enable_feature".to_string(),
                        value: ConfigValue::Boolean(true),
                    },
                    ConfigOverride {
                        key: "max_threads".to_string(),
                        value: ConfigValue::Integer(4),
                    },
                    ConfigOverride {
                        key: "log_prefix".to_string(),
                        value: ConfigValue::String("TEST_PREFIX".to_string()),
                    },
                    ConfigOverride {
                        key: "allowed_ports".to_string(),
                        value: ConfigValue::Vector(vec![ConfigValue::Integer(8080)]),
                    },
                ],
                selected_mocks: vec![],
                protocol_connections: vec![],
            }],
            protocol_connections: vec![],
            ..Default::default()
        };

        let result = check_consistency(&ast, Some(&manifest));

        assert!(result.is_ok(), "Expected linting to pass with valid config keys and types");
    }

    #[test]
    fn test_lint_config_unknown_key_fails_with_suggestion() {
        let mut config_schema = HashMap::new();
        config_schema.insert("fix_capitalization".to_string(), ConfigType::Boolean);

        let manifest = ComponentManifest { config_schema, ..Default::default() };

        let ast = ParsedAstResult {
            mock_declarations: vec![],
            test_functions: vec![TestFunction {
                function_name: "test_unknown_key".to_string(),
                config_overrides: vec![ConfigOverride {
                    key: "fix_capital".to_string(),
                    value: ConfigValue::Boolean(true),
                }],
                selected_mocks: vec![],
                protocol_connections: vec![],
            }],
            protocol_connections: vec![],
            ..Default::default()
        };

        let result = check_consistency(&ast, Some(&manifest));

        assert!(result.is_err(), "Expected linting to fail due to unknown config key");
        let errors = result.unwrap_err();
        assert_eq!(errors.len(), 1);
        match &errors[0] {
            LintError::UnknownConfigKey { key, suggestion, function_name } => {
                assert_eq!(key, "fix_capital");
                assert_eq!(suggestion.as_deref(), Some("fix_capitalization"));
                assert_eq!(function_name, "test_unknown_key");
            }
            _ => panic!("Expected LintError::UnknownConfigKey variant"),
        }
    }

    #[test]
    fn test_lint_config_type_mismatch_fails() {
        let mut config_schema = HashMap::new();
        config_schema.insert("max_threads".to_string(), ConfigType::Int64);

        let manifest = ComponentManifest { config_schema, ..Default::default() };

        let ast = ParsedAstResult {
            mock_declarations: vec![],
            test_functions: vec![TestFunction {
                function_name: "test_type_mismatch".to_string(),
                config_overrides: vec![ConfigOverride {
                    key: "max_threads".to_string(),
                    value: ConfigValue::String("four".to_string()),
                }],
                selected_mocks: vec![],
                protocol_connections: vec![],
            }],
            protocol_connections: vec![],
            ..Default::default()
        };

        let result = check_consistency(&ast, Some(&manifest));

        assert!(result.is_err(), "Expected linting to fail due to config type mismatch");
        let errors = result.unwrap_err();
        assert_eq!(errors.len(), 1);
        match &errors[0] {
            LintError::ConfigTypeMismatch { key, expected, actual, function_name } => {
                assert_eq!(key, "max_threads");
                assert_eq!(expected, &ConfigType::Int64);
                assert_eq!(actual, &ConfigType::String);
                assert_eq!(function_name, "test_type_mismatch");
            }
            _ => panic!("Expected LintError::ConfigTypeMismatch variant"),
        }
    }

    #[test]
    fn test_lint_unmatched_mock_protocol_warning() {
        let manifest = ComponentManifest {
            used_protocols: vec!["fuchsia.logger.LogSink".to_string()],
            ..Default::default()
        };

        let ast = ParsedAstResult {
            mock_declarations: vec![MockDeclaration {
                struct_name: "MockUnusedService".to_string(),
                protocol: "fuchsia.unused.UnusedProtocol".to_string(),
                has_control_impl: false,
                control_methods: vec![],
            }],
            test_functions: vec![],
            protocol_connections: vec![],
            ..Default::default()
        };

        let result = check_consistency(&ast, Some(&manifest));

        assert!(
            result.is_err(),
            "Expected linting to fail/warn when mocked protocol is not used by CUT"
        );
        let errors = result.unwrap_err();
        assert_eq!(errors.len(), 1);
        match &errors[0] {
            LintError::UnmatchedMockProtocol { protocol, struct_name } => {
                assert_eq!(protocol, "fuchsia.unused.UnusedProtocol");
                assert_eq!(struct_name, "MockUnusedService");
            }
            _ => panic!("Expected LintError::UnmatchedMockProtocol variant"),
        }
    }

    #[test]
    fn test_auto_inferred_capability_routes() {
        let manifest = ComponentManifest {
            used_protocols: vec!["fuchsia.emoji.EmojiReverser".to_string()],
            exposed_protocols: vec!["fuchsia.text.Text".to_string()],
            ..Default::default()
        };

        let ast = ParsedAstResult {
            mock_declarations: vec![MockDeclaration {
                struct_name: "MockEmojiService".to_string(),
                protocol: "fuchsia.emoji.EmojiReverser".to_string(),
                has_control_impl: false,
                control_methods: vec![],
            }],
            test_functions: vec![],
            protocol_connections: vec![],
            ..Default::default()
        };

        let result = check_consistency(&ast, Some(&manifest));

        assert!(result.is_ok(), "Expected linting to succeed and auto-infer routes");
        let auto_routes = result.unwrap();
        assert_eq!(auto_routes.routes.len(), 2);
        assert!(auto_routes.routes.contains(&CapabilityRoute {
            protocol: "fuchsia.emoji.EmojiReverser".to_string(),
            source: INJECTABLE_UNIVERSE_MONIKER.to_string(),
            target: COMPONENT_UNDER_TEST_MONIKER.to_string(),
        }));
        assert!(auto_routes.routes.contains(&CapabilityRoute {
            protocol: "fuchsia.text.Text".to_string(),
            source: COMPONENT_UNDER_TEST_MONIKER.to_string(),
            target: TEST_DRIVER_MONIKER.to_string(),
        }));
    }

    #[test]
    fn test_get_fallback_protocols_parsing() {
        let ast = ParsedAstResult {
            mock_declarations: vec![],
            test_functions: vec![],
            protocol_connections: vec![
                "fidl_fuchsia_driver_framework::TopologyMarker".to_string(),
                "fuchsia.unknown.Protocol".to_string(),
            ],
            ..Default::default()
        };

        let fallbacks = get_fallback_protocols(&ast, None);

        assert_eq!(fallbacks.len(), 2);
        assert_eq!(fallbacks[0], "fuchsia.driver.framework.Topology");
        assert_eq!(fallbacks[1], "fuchsia.unknown.Protocol");
    }

    #[test]
    fn test_resolve_rust_marker_preserves_underscored_fidl_library() {
        let known = vec![
            "fuchsia.hardware_usb.Device".to_string(),
            "google.device_property.Reader".to_string(),
        ];
        assert_eq!(
            resolve_rust_marker_to_fidl("fidl_fuchsia_hardware_usb::DeviceMarker", &known),
            "fuchsia.hardware_usb.Device"
        );
        assert_eq!(
            resolve_rust_marker_to_fidl("fidl_google_device_property::ReaderMarker", &known),
            "google.device_property.Reader"
        );
        assert_eq!(
            resolve_rust_marker_to_fidl("super::fidl_fuchsia_hardware_usb::DeviceMarker", &known),
            "fuchsia.hardware_usb.Device"
        );
    }

    #[test]
    fn test_validate_uint32_and_vector_string_config() {
        let mut config_schema = std::collections::HashMap::new();
        config_schema.insert("switch_case".to_string(), ConfigType::Boolean);
        config_schema.insert("max_retries".to_string(), ConfigType::Uint32);
        config_schema
            .insert("tags".to_string(), ConfigType::VectorOf(Box::new(ConfigType::String)));
        let manifest = ComponentManifest {
            used_protocols: vec![
                "fuchsia.logger.LogSink".to_string(),
                "fuchsia.examples.reverser.Replacer".to_string(),
                "fuchsia.hardware_usb.Device".to_string(),
            ],
            exposed_protocols: vec!["fuchsia.examples.reverser.Reverser".to_string()],
            config_schema,
            ..Default::default()
        };

        // Positive validation with uint32 and vector<string>
        let valid_ast = ParsedAstResult {
            mock_declarations: vec![],
            test_functions: vec![TestFunction {
                function_name: "test_cml_config".to_string(),
                config_overrides: vec![
                    ConfigOverride {
                        key: "switch_case".to_string(),
                        value: ConfigValue::Boolean(true),
                    },
                    ConfigOverride {
                        key: "max_retries".to_string(),
                        value: ConfigValue::Integer(5),
                    },
                    ConfigOverride {
                        key: "tags".to_string(),
                        value: ConfigValue::Vector(vec![
                            ConfigValue::String("a".to_string()),
                            ConfigValue::String("b".to_string()),
                        ]),
                    },
                ],
                selected_mocks: vec![],
                protocol_connections: vec![],
            }],
            protocol_connections: vec![],
            ..Default::default()
        };
        assert!(check_consistency(&valid_ast, Some(&manifest)).is_ok());

        // Negative integer for uint32 must fail validation
        let invalid_uint_ast = ParsedAstResult {
            mock_declarations: vec![],
            test_functions: vec![TestFunction {
                function_name: "test_negative_uint".to_string(),
                config_overrides: vec![ConfigOverride {
                    key: "max_retries".to_string(),
                    value: ConfigValue::Integer(-1),
                }],
                selected_mocks: vec![],
                protocol_connections: vec![],
            }],
            protocol_connections: vec![],
            ..Default::default()
        };
        assert!(check_consistency(&invalid_uint_ast, Some(&manifest)).is_err());
    }

    #[test]
    fn test_u64_max_i64_min_and_out_of_range_diagnostics() {
        let mut config_schema = HashMap::new();
        config_schema.insert("big_mask".to_string(), ConfigType::Uint64);
        config_schema.insert("min_offset".to_string(), ConfigType::Int64);
        config_schema.insert("small_byte".to_string(), ConfigType::Uint8);
        let manifest = ComponentManifest { config_schema, ..Default::default() };

        let valid_ast = ParsedAstResult {
            test_functions: vec![TestFunction {
                function_name: "test_bounds_ok".to_string(),
                config_overrides: vec![
                    ConfigOverride {
                        key: "big_mask".to_string(),
                        value: ConfigValue::Integer(u64::MAX as i128),
                    },
                    ConfigOverride {
                        key: "min_offset".to_string(),
                        value: ConfigValue::Integer(i64::MIN as i128),
                    },
                ],
                selected_mocks: vec![],
                protocol_connections: vec![],
            }],
            ..Default::default()
        };
        assert!(check_consistency(&valid_ast, Some(&manifest)).is_ok());

        let invalid_ast = ParsedAstResult {
            test_functions: vec![TestFunction {
                function_name: "test_bounds_err".to_string(),
                config_overrides: vec![
                    ConfigOverride {
                        key: "big_mask".to_string(),
                        value: ConfigValue::Integer(u64::MAX as i128 + 1),
                    },
                    ConfigOverride {
                        key: "min_offset".to_string(),
                        value: ConfigValue::Integer(i64::MIN as i128 - 1),
                    },
                    ConfigOverride {
                        key: "small_byte".to_string(),
                        value: ConfigValue::Integer(300),
                    },
                ],
                selected_mocks: vec![],
                protocol_connections: vec![],
            }],
            ..Default::default()
        };
        let errs = check_consistency(&invalid_ast, Some(&manifest)).unwrap_err();
        assert_eq!(errs.len(), 3);
        assert!(matches!(errs[2], LintError::ConfigValueOutOfRange { .. }));
        assert!(errs[2].to_string().contains("out of range"));
        assert!(errs[2].to_string().contains("300"));
    }

    #[test]
    fn test_fallback_protocols_not_added_when_manifest_exposes_protocols() {
        let manifest = ComponentManifest {
            exposed_protocols: vec!["fuchsia.examples.reverser.Reverser".to_string()],
            ..Default::default()
        };
        let ast = ParsedAstResult {
            protocol_connections: vec!["fidl_fuchsia_component::EventStreamMarker".to_string()],
            ..Default::default()
        };
        let routes = check_consistency(&ast, Some(&manifest)).expect("should pass consistency");
        assert_eq!(
            routes.routes,
            vec![CapabilityRoute {
                protocol: "fuchsia.examples.reverser.Reverser".to_string(),
                source: COMPONENT_UNDER_TEST_MONIKER.to_string(),
                target: TEST_DRIVER_MONIKER.to_string(),
            }]
        );
    }

    #[test]
    fn test_find_out_of_range_integer() {
        assert_eq!(
            find_out_of_range_integer(&ConfigType::Uint8, &ConfigValue::Integer(256)),
            Some("256".to_string())
        );
        assert_eq!(find_out_of_range_integer(&ConfigType::Uint8, &ConfigValue::Integer(255)), None);
        assert_eq!(
            find_out_of_range_integer(
                &ConfigType::VectorOf(Box::new(ConfigType::Int8)),
                &ConfigValue::Vector(vec![ConfigValue::Integer(10), ConfigValue::Integer(-200)]),
            ),
            Some("-200".to_string())
        );
    }

    #[test]
    fn test_calculate_levenshtein_distance() {
        assert_eq!(calculate_levenshtein_distance("kitten", "sitting"), 3);
        assert_eq!(calculate_levenshtein_distance("flaw", "lawn"), 2);
    }

    #[test]
    fn test_find_closest_config_key_suggestion() {
        let valid = vec!["enable_foo".to_string(), "max_val".to_string()];

        // Minor typo
        assert_eq!(
            find_closest_config_key_suggestion("enable_fo", valid.iter()).as_deref(),
            Some("enable_foo")
        );

        // Entirely different string
        assert_eq!(find_closest_config_key_suggestion("totally_unrelated", valid.iter()), None);
    }

    #[test]
    fn test_extracted_consistency_checker_helpers() {
        assert!(ConfigType::Uint8.matches_integer_bounds(255));
        assert!(!ConfigType::Uint8.matches_integer_bounds(256));
        assert!(ConfigType::Int8.matches_integer_bounds(-128));
        assert!(!ConfigType::Int8.matches_integer_bounds(-129));
        let uint16_vector_type = ConfigType::VectorOf(Box::new(ConfigType::Uint16));
        assert!(uint16_vector_type.matches_value(&ConfigValue::Vector(vec![
            ConfigValue::Integer(0),
            ConfigValue::Integer(65535),
        ])));
        assert!(
            !uint16_vector_type.matches_value(&ConfigValue::Vector(vec![ConfigValue::Integer(-1)]))
        );

        let known = vec!["fuchsia.hardware_usb.Device".to_string()];
        assert_eq!(
            find_matching_known_protocol("fidl_fuchsia_hardware_usb", "Device", &known).as_deref(),
            Some("fuchsia.hardware_usb.Device")
        );
        assert_eq!(find_matching_known_protocol("fidl_fuchsia_other", "Device", &known), None);
    }
}
