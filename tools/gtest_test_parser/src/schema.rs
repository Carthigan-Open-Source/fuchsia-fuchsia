// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TestStatus {
    #[serde(rename = "PASS")]
    Pass,
    #[serde(rename = "FAIL")]
    Fail,
    #[serde(rename = "ABORT")]
    Abort,
    #[serde(rename = "SKIP")]
    Skip,
    #[serde(rename = "INFRA_FAIL")]
    InfraFail,
    #[serde(rename = "EXONERATED")]
    Exonerated,
}

impl TestStatus {
    /// Returns true if the status represents a failure condition.
    /// Note: This considers infra failures and aborts (timeouts) as failures,
    /// matching ResultDB ingestion requirements (only PASS and SKIP are non-failures).
    pub fn is_failure(&self) -> bool {
        !matches!(self, TestStatus::Pass | TestStatus::Skip)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureReasonError {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureReason {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<FailureReasonError>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_errors_count: Option<i32>,
}

impl FailureReason {
    pub fn from_message(message: &str) -> Option<Self> {
        let trimmed_message = message.trim();
        if trimmed_message.is_empty() {
            None
        } else {
            Some(Self {
                errors: Some(vec![FailureReasonError {
                    message: Some(trimmed_message.to_string()),
                    trace: None,
                }]),
                truncated_errors_count: None,
            })
        }
    }
}

fn serialize_duration_nanos<S>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_u128(duration.as_nanos())
}

fn deserialize_duration_nanos<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let nanos = u128::deserialize(deserializer)?;
    let secs = (nanos / 1_000_000_000) as u64;
    let subsec_nanos = (nanos % 1_000_000_000) as u32;
    Ok(Duration::new(secs, subsec_nanos))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCaseResult {
    pub display_name: String,
    pub suite_name: String,
    pub case_name: String,
    pub status: TestStatus,
    #[serde(
        rename = "duration_nanos",
        serialize_with = "serialize_duration_nanos",
        deserialize_with = "deserialize_duration_nanos"
    )]
    pub duration: Duration,
    pub format: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<FailureReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResult {
    pub cases: Vec<TestCaseResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_succeeded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub teardown_succeeded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

/// Result of parsing GoogleTest stdout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedOutput {
    pub cases: Vec<TestCaseResult>,
    /// Whether a `[ RUN ]` test case was still in progress at EOF (for example,
    /// due to a mid-case crash or timeout).
    pub unfinished_case_at_eof: bool,
}

/// Observed execution lifecycle of a test binary run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleOutcome {
    /// No lifecycle was observed (e.g. a non-GTest single test with no parsed cases).
    Unobserved,
    /// Failed during setup or before the test binary could start.
    SetupFailed,
    /// Setup succeeded, but execution stopped during a test case before teardown.
    InterruptedInCase,
    /// Setup succeeded, but execution failed during teardown or outside of test cases.
    TeardownFailed,
    /// Both setup and teardown finished cleanly, regardless of test case failures.
    Completed,
}

impl LifecycleOutcome {
    /// Converts this outcome into the `(setup_succeeded, teardown_succeeded)`
    /// JSON fields on `TestResult`.
    pub fn to_flags(self) -> (Option<bool>, Option<bool>) {
        match self {
            LifecycleOutcome::Unobserved => (None, None),
            LifecycleOutcome::SetupFailed => (Some(false), None),
            LifecycleOutcome::InterruptedInCase => (Some(true), None),
            LifecycleOutcome::TeardownFailed => (Some(true), Some(false)),
            LifecycleOutcome::Completed => (Some(true), Some(true)),
        }
    }
}

/// Outcome of running the test binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildExit {
    StartFailed,
    Success,
    /// Exit code 1, which GoogleTest uses when a test case fails.
    TestFailure,
    Abnormal,
}

impl ChildExit {
    /// Returns the lifecycle outcome for a parsed test run.
    ///
    /// Runs that produce no parsed GoogleTest cases (for example, single
    /// non-GTest boot tests) leave lifecycle unobserved so they remain eligible
    /// for flake exoneration, except when the binary fails to start. If a test
    /// case was still running at EOF (`parsed.unfinished_case_at_eof`),
    /// execution is reported as `InterruptedInCase` so the failure is attributed
    /// to that case rather than teardown.
    pub fn lifecycle(self, parsed: &ParsedOutput) -> LifecycleOutcome {
        match self {
            ChildExit::StartFailed => LifecycleOutcome::SetupFailed,
            _ if parsed.cases.is_empty() => LifecycleOutcome::Unobserved,
            ChildExit::Success => LifecycleOutcome::Completed,
            ChildExit::TestFailure | ChildExit::Abnormal if parsed.unfinished_case_at_eof => {
                LifecycleOutcome::InterruptedInCase
            }
            ChildExit::TestFailure if parsed.cases.iter().any(|case| case.status.is_failure()) => {
                LifecycleOutcome::Completed
            }
            ChildExit::TestFailure | ChildExit::Abnormal => LifecycleOutcome::TeardownFailed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_json_serialization() {
        let case_result = TestCaseResult {
            display_name: "Suite.Case".to_string(),
            suite_name: "Suite".to_string(),
            case_name: "Case".to_string(),
            status: TestStatus::Pass,
            duration: Duration::from_millis(4),
            format: "GoogleTest".to_string(),
            failure_reason: None,
            output_files: None,
            output_dir: None,
        };

        let json_value = serde_json::to_value(&case_result).expect("serialization succeeds");
        assert_eq!(json_value["display_name"], "Suite.Case");
        assert_eq!(json_value["status"], "PASS");
        assert_eq!(json_value["duration_nanos"], 4_000_000);
        assert_eq!(json_value["format"], "GoogleTest");
    }

    #[test]
    fn test_result_lifecycle_serialization() {
        let unset = TestResult {
            cases: vec![],
            setup_succeeded: None,
            teardown_succeeded: None,
            exit_code: None,
        };
        let unset_json = serde_json::to_value(&unset).expect("serialization succeeds");
        assert!(unset_json.get("setup_succeeded").is_none());
        assert!(unset_json.get("teardown_succeeded").is_none());
        assert!(unset_json.get("exit_code").is_none());

        let set = TestResult {
            cases: vec![],
            setup_succeeded: Some(true),
            teardown_succeeded: Some(false),
            exit_code: Some(40),
        };
        let set_json = serde_json::to_value(&set).expect("serialization succeeds");
        assert_eq!(set_json["setup_succeeded"], true);
        assert_eq!(set_json["teardown_succeeded"], false);
        assert_eq!(set_json["exit_code"], 40);
    }

    fn case_with_status(status: TestStatus) -> TestCaseResult {
        TestCaseResult {
            display_name: "Suite.Case".to_string(),
            suite_name: "Suite".to_string(),
            case_name: "Case".to_string(),
            status,
            duration: Duration::ZERO,
            format: "GoogleTest".to_string(),
            failure_reason: None,
            output_files: None,
            output_dir: None,
        }
    }

    #[test]
    fn test_lifecycle_outcome_to_flags() {
        assert_eq!(LifecycleOutcome::Unobserved.to_flags(), (None, None));
        assert_eq!(LifecycleOutcome::SetupFailed.to_flags(), (Some(false), None));
        assert_eq!(LifecycleOutcome::InterruptedInCase.to_flags(), (Some(true), None));
        assert_eq!(LifecycleOutcome::TeardownFailed.to_flags(), (Some(true), Some(false)));
        assert_eq!(LifecycleOutcome::Completed.to_flags(), (Some(true), Some(true)));
    }

    #[test]
    fn test_child_exit_lifecycle() {
        let passed = case_with_status(TestStatus::Pass);
        let failed = case_with_status(TestStatus::Fail);
        let empty = ParsedOutput { cases: vec![], unfinished_case_at_eof: false };
        let passed_only =
            ParsedOutput { cases: vec![passed.clone()], unfinished_case_at_eof: false };
        let with_failure = ParsedOutput {
            cases: vec![passed.clone(), failed.clone()],
            unfinished_case_at_eof: false,
        };
        let mid_case = ParsedOutput { cases: vec![passed, failed], unfinished_case_at_eof: true };

        assert_eq!(ChildExit::StartFailed.lifecycle(&empty), LifecycleOutcome::SetupFailed);
        assert_eq!(ChildExit::Success.lifecycle(&empty), LifecycleOutcome::Unobserved);
        assert_eq!(ChildExit::Success.lifecycle(&passed_only), LifecycleOutcome::Completed);
        assert_eq!(ChildExit::TestFailure.lifecycle(&with_failure), LifecycleOutcome::Completed);
        assert_eq!(
            ChildExit::TestFailure.lifecycle(&mid_case),
            LifecycleOutcome::InterruptedInCase
        );
        assert_eq!(
            ChildExit::TestFailure.lifecycle(&passed_only),
            LifecycleOutcome::TeardownFailed
        );
        assert_eq!(ChildExit::TestFailure.lifecycle(&empty), LifecycleOutcome::Unobserved);
        assert_eq!(ChildExit::Abnormal.lifecycle(&passed_only), LifecycleOutcome::TeardownFailed);
        assert_eq!(ChildExit::Abnormal.lifecycle(&mid_case), LifecycleOutcome::InterruptedInCase);
        assert_eq!(ChildExit::Abnormal.lifecycle(&empty), LifecycleOutcome::Unobserved);
    }
}
