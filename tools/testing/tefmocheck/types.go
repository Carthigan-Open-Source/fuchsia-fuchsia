// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package tefmocheck

import (
	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
)

// TestingOutputs are the outputs of a testing Swarming task that are analyzed by a FailureModeCheck.
type TestingOutputs struct {
	TestSummary           *runtests.TestSummary
	SwarmingSummary       *SwarmingTaskSummary
	SerialLogs            [][]byte
	SwarmingOutput        []byte
	SwarmingOutputPerTest []TestLog
	Syslogs               [][]byte
	SyslogsPerTest        [][]TestLog
}

func (to *TestingOutputs) getLogsPerTest(logs [][]byte, cache *[][]TestLog) [][]TestLog {
	if *cache != nil {
		return *cache
	}
	if to.TestSummary == nil || len(to.TestSummary.Tests) == 0 {
		return nil
	}
	var res [][]TestLog
	for _, log := range logs {
		split := splitLogByTestTime(log, to.TestSummary.Tests)
		if split != nil {
			res = append(res, split)
		}
	}
	*cache = res
	return res
}

func (to *TestingOutputs) getSyslogsPerTest() [][]TestLog {
	return to.getLogsPerTest(to.Syslogs, &to.SyslogsPerTest)
}

// logs returns the raw byte slices for the given log type.
func (to *TestingOutputs) logs(lt logType) [][]byte {
	switch lt {
	case swarmingOutputType:
		return [][]byte{to.SwarmingOutput}
	case syslogType:
		return to.Syslogs
	case serialLogType:
		return to.SerialLogs
	default:
		return nil
	}
}

// perTestLogs returns any per-test logs for the given log type, lazily splitting
// by test time window if necessary. Only swarmingOutputType and syslogType support
// per-test logs; serialLogType is intentionally omitted to avoid false positives
// from serial buffer latency and console command interleaving between sequential tests.
func (to *TestingOutputs) perTestLogs(lt logType) [][]TestLog {
	switch lt {
	case swarmingOutputType:
		if len(to.SwarmingOutputPerTest) > 0 {
			return [][]TestLog{to.SwarmingOutputPerTest}
		}
		return nil
	case syslogType:
		return to.getSyslogsPerTest()
	default:
		return nil
	}
}

// allLogs returns both raw byte slices and per-test logs for the given log type.
func (to *TestingOutputs) allLogs(lt logType) (raw [][]byte, perTest [][]TestLog) {
	return to.logs(lt), to.perTestLogs(lt)
}

type logType string

// It's not necessary for correctness, but it makes the output easier for users if these
// strings match the file names that the recipes use for these logs. See the link above
// each constant for the relevant recipes code.
const (
	// https://fuchsia.googlesource.com/infra/recipes/+/cac1bc9f13f9349228e917dfae26bb85b1a290a8/recipe_modules/testing_requests/api.py#32
	serialLogType logType = "serial_log.txt"
	// https://fuchsia.googlesource.com/infra/recipes/+/cac1bc9f13f9349228e917dfae26bb85b1a290a8/recipe_modules/testing/api.py#22
	swarmingOutputType logType = "infra_and_test_std_and_klog.txt"
	// https://fuchsia.googlesource.com/infra/recipes/+/cac1bc9f13f9349228e917dfae26bb85b1a290a8/recipe_modules/testing_requests/api.py#33
	syslogType logType = "syslog.txt"
)

type logBlock struct {
	startString string
	endString   string
}

// FailureModeCheck checks whether a failure mode appears.
type FailureModeCheck interface {
	// Check analyzes TestingOutputs and returns true if the failure mode was detected.
	Check(*TestingOutputs) bool
	// Name is the name of this check.
	Name() string
	// DebugText is human-readable text intended to help debug a check failure.
	DebugText() string
	// OutputFiles are paths associated with this check. Often empty.
	OutputFiles() []string
	// IsFlake is true if the check is associated with a flaked test and
	// this check should also be reported as a flake instead of a failure.
	IsFlake() bool
	// Tags are the tags to append to the test result.
	Tags() []build.TestTag
	// Category returns the explicit FailureCategory configured on this check.
	Category() runtests.FailureCategory
	// InfraDomain returns the optional infrastructure domain ("tools" or
	// "environment") when Category is "infra", or "" if unset.
	InfraDomain() runtests.InfraDomain
	// IsExoneration is true if the check should exonerate the matching test.
	IsExoneration() bool
	// FailureReason is the human-readable error message.
	FailureReason() string
	// EmitTopLevelTest is true if the check should emit a synthetic top-level
	// test (testing_failure_mode/...) and record itself in FailureModeSummary.
	// When false, matching checks still enrich FailureReason.Errors on matching
	// failing tests and test cases without failing the shard or blocking
	// subsequent checks from emitting a top-level test.
	EmitTopLevelTest() bool
	// TestName returns the name of the test this check is attributed to,
	// or an empty string if the check is global (not attributed to a specific test).
	// When non-empty, failure reason enrichment and exoneration apply only to that
	// specific test instead of all failed tests.
	TestName() string
}

// baseCheck provides default implementations of the FailureModeCheck interface.
// All types that inherit from baseCheck should override the Check() and Name() functions.
type baseCheck struct {
}

func (c baseCheck) Check(*TestingOutputs) bool {
	return true
}

func (c baseCheck) Name() string {
	return ""
}

func (c baseCheck) DebugText() string {
	return ""
}

func (c baseCheck) OutputFiles() []string {
	return []string{}
}

func (c baseCheck) IsFlake() bool {
	return false
}

func (c baseCheck) Tags() []build.TestTag {
	return nil
}

func (c baseCheck) InfraDomain() runtests.InfraDomain {
	return ""
}

func (c baseCheck) IsExoneration() bool {
	return false
}

func (c baseCheck) FailureReason() string {
	return ""
}

func (c baseCheck) EmitTopLevelTest() bool {
	return true
}

func (c baseCheck) TestName() string {
	return ""
}

// isPassingOrExonerated reports whether a test outcome is recovered (either
// passed outright or stability-exonerated by ApplyStabilityExoneration before
// RunChecks runs).
func isPassingOrExonerated(status runtests.TestStatus) bool {
	return status == runtests.TestSuccess || status == runtests.TestExonerated
}

// allTestsPassedOrExonerated reports whether all tests passed or were
// exonerated; when ignoreFlakes is true, an earlier failure cleared by a later
// passing or exonerated run counts as recovered.
func allTestsPassedOrExonerated(tests []runtests.TestDetails, ignoreFlakes bool) bool {
	var failedTests map[string]struct{}
	for _, test := range tests {
		if !isPassingOrExonerated(test.Status) {
			if !ignoreFlakes {
				return false
			}
			if failedTests == nil {
				failedTests = make(map[string]struct{})
			}
			failedTests[test.Name] = struct{}{}
		} else if ignoreFlakes {
			// If a later run of a failed test passed or was exonerated,
			// remove it from the list of failed tests.
			delete(failedTests, test.Name)
		}
	}
	return len(failedTests) == 0
}
