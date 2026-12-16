// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use diagnostics_log_types_serde::{Severity, optional_severity};
use serde::{Deserialize, Serialize};
use std::cmp::{Eq, PartialEq};
use std::fmt::Debug;

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "schema_id")]
pub enum TestList {
    #[serde(rename = "experimental")]
    Experimental { data: Vec<TestListEntry> },
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TestListEntry {
    /// The name of the test.
    ///
    /// MUST BE unique within the test list file.
    pub name: String,

    /// Arbitrary labels for this test list.
    ///
    /// No format requirements are imposed on these labels,
    /// but for GN this is typically a build label.
    pub labels: Vec<String>,

    // Arbitrary tags for this test suite.
    pub tags: Vec<TestTag>,

    // Instructions for how to execute this test.
    // If missing, this test cannot be executed by ffx test.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionEntry>,
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize, PartialOrd, Ord, Clone)]
pub struct TestTag {
    pub key: String,
    pub value: String,
}

impl TestTag {
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self { key: key.into(), value: value.into() }
    }
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(tag = "type")]
pub enum ExecutionEntry {
    #[serde(rename = "fuchsia_component")]
    /// The test is executed as a Fuchsia component on a target device.
    FuchsiaComponent(FuchsiaComponentExecutionEntry),
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FuchsiaComponentExecutionEntry {
    /// The URL of the component to execute.
    pub component_url: String,

    /// Command line arguments passed to the test for execution.
    #[serde(default = "Vec::new", skip_serializing_if = "Vec::is_empty")]
    pub test_args: Vec<String>,

    /// The number of seconds to wait before the test is killed and marked "timed out".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<std::num::NonZeroU32>,

    /// Filters for which test cases in the suite to execute.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_filters: Option<Vec<String>>,

    /// Whether an empty set of test cases counts as success or failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_cases_equals_success: Option<bool>,

    /// If true, test cases in the suite marked "disabled" will be run anyway.
    #[serde(default)]
    pub also_run_disabled_tests: bool,

    /// The number of test cases to run in parallel.
    ///
    /// This value is a hint to the test runner, which is free to
    /// override the preference. If unset, a value is chosen by the
    /// test runner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel: Option<u16>,

    /// The maximum severity of logs the test is allowed to write.
    ///
    /// This may be used to catch log spam from components by ensuring
    /// that all logging during test execution is equal to or below
    /// this level.
    #[serde(default, with = "optional_severity", skip_serializing_if = "Option::is_none")]
    pub max_severity_logs: Option<Severity>,

    /// The minimum severity of logs the test will be asked to produce.
    ///
    /// This may be used to request DEBUG or TRACE level logs from tests
    /// which only produce INFO and above by default.
    #[serde(default, with = "optional_severity", skip_serializing_if = "Option::is_none")]
    pub min_severity_logs: Option<Severity>,

    /// The moniker of the realm to to run this test in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub realm: Option<String>,

    /// If true, indicates that test_manager should create no exception channels as it would
    /// otherwise do to detect panics. Some tests that create exception channels at the job
    /// level will fail if test_manager creates its customary exception channels.
    #[serde(default)]
    pub create_no_exception_channel: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialize_skips_none_and_empty_optional_fields() {
        let host_entry = TestListEntry {
            name: "host_test".to_string(),
            labels: vec!["//src:host_test".to_string()],
            tags: vec![],
            execution: None,
        };
        let host_json = serde_json::to_value(&host_entry).expect("serialize host entry");
        let host_obj = host_json.as_object().expect("host entry JSON object");
        assert!(!host_obj.contains_key("execution"));
        let host_roundtrip: TestListEntry =
            serde_json::from_value(host_json).expect("deserialize host entry");
        assert_eq!(host_roundtrip, host_entry);

        let component_exec = FuchsiaComponentExecutionEntry {
            component_url: "fuchsia-pkg://fuchsia.com/pkg#meta/test.cm".to_string(),
            test_args: vec![],
            timeout_seconds: None,
            test_filters: None,
            no_cases_equals_success: None,
            also_run_disabled_tests: false,
            parallel: None,
            max_severity_logs: None,
            min_severity_logs: None,
            realm: None,
            create_no_exception_channel: false,
        };
        let component_entry = TestListEntry {
            name: "component_test".to_string(),
            labels: vec!["//src:component_test".to_string()],
            tags: vec![],
            execution: Some(ExecutionEntry::FuchsiaComponent(component_exec)),
        };
        let comp_json = serde_json::to_value(&component_entry).expect("serialize component entry");
        let exec_obj =
            comp_json.get("execution").and_then(|v| v.as_object()).expect("execution JSON object");
        for omitted_key in [
            "test_args",
            "timeout_seconds",
            "test_filters",
            "no_cases_equals_success",
            "parallel",
            "max_severity_logs",
            "min_severity_logs",
            "realm",
        ] {
            assert!(
                !exec_obj.contains_key(omitted_key),
                "expected key {omitted_key:?} to be omitted, got {exec_obj:?}"
            );
        }

        let comp_roundtrip: TestListEntry =
            serde_json::from_value(comp_json).expect("deserialize component entry");
        assert_eq!(comp_roundtrip, component_entry);
    }

    #[test]
    fn serialize_preserves_populated_optional_fields() {
        let populated = TestListEntry {
            name: "populated_test".to_string(),
            labels: vec!["//src:populated_test".to_string()],
            tags: vec![TestTag::new("hermetic", "true")],
            execution: Some(ExecutionEntry::FuchsiaComponent(FuchsiaComponentExecutionEntry {
                component_url: "fuchsia-pkg://fuchsia.com/pkg#meta/test.cm".to_string(),
                test_args: vec!["--flag".to_string()],
                timeout_seconds: std::num::NonZeroU32::new(60),
                test_filters: Some(vec!["-disabled".to_string()]),
                no_cases_equals_success: Some(true),
                also_run_disabled_tests: true,
                parallel: Some(4),
                max_severity_logs: Some(Severity::Warn),
                min_severity_logs: Some(Severity::Info),
                realm: Some("/core/testing:system-tests".to_string()),
                create_no_exception_channel: true,
            })),
        };
        let json_val = serde_json::to_value(&populated).expect("serialize populated entry");
        let exec_obj =
            json_val.get("execution").and_then(|v| v.as_object()).expect("execution JSON object");
        for expected_key in [
            "test_args",
            "timeout_seconds",
            "test_filters",
            "no_cases_equals_success",
            "parallel",
            "max_severity_logs",
            "min_severity_logs",
            "realm",
        ] {
            assert!(
                exec_obj.contains_key(expected_key),
                "expected key {expected_key:?} to be present, got {exec_obj:?}"
            );
        }
        let roundtrip: TestListEntry =
            serde_json::from_value(json_val).expect("deserialize populated entry");
        assert_eq!(roundtrip, populated);
    }
}
