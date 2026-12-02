// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package tefmocheck

import (
	"bytes"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"go.fuchsia.dev/fuchsia/tools/testing/runtests"

	"github.com/google/go-cmp/cmp"
	"github.com/google/go-cmp/cmp/cmpopts"
)

type alwaysTrueCheck struct {
	baseCheck
	outputsDir string
}

func (c alwaysTrueCheck) Check(*TestingOutputs) bool {
	return true
}

func (c alwaysTrueCheck) Name() string {
	return "always_true"
}

func (c alwaysTrueCheck) DebugText() string {
	return "True dat"
}

func (c alwaysTrueCheck) OutputFiles() []string {
	return []string{filepath.Join(c.outputsDir, "true.txt")}
}

func (c alwaysTrueCheck) Category() runtests.FailureCategory {
	return ""
}

type alwaysFalseCheck struct{ baseCheck }

func (c alwaysFalseCheck) Check(*TestingOutputs) bool {
	return false
}

func (c alwaysFalseCheck) Name() string {
	return "always_false"
}

func (c alwaysFalseCheck) DebugText() string {
	return "Lies!"
}

func (c alwaysFalseCheck) OutputFiles() []string {
	return []string{}
}

func (c alwaysFalseCheck) Category() runtests.FailureCategory {
	return ""
}

type alwaysFlakeCheck struct{ baseCheck }

func (c alwaysFlakeCheck) Check(*TestingOutputs) bool {
	return true
}

func (c alwaysFlakeCheck) Name() string {
	return "always_flake"
}

func (c alwaysFlakeCheck) IsFlake() bool {
	return true
}

func (c alwaysFlakeCheck) Category() runtests.FailureCategory {
	return ""
}

type infraFailureCheck struct {
	baseCheck
}

func (c infraFailureCheck) Check(*TestingOutputs) bool {
	return true
}

func (c infraFailureCheck) Name() string {
	return "always_infra"
}

func (c infraFailureCheck) DebugText() string {
	return "Infra failure"
}

func (c infraFailureCheck) Category() runtests.FailureCategory {
	return runtests.CategoryInfra
}

type categorizedCheck struct {
	baseCheck
	name          string
	category      runtests.FailureCategory
	infraDomain   runtests.InfraDomain
	isFlake       bool
	failureReason string
}

func (c categorizedCheck) Name() string                       { return c.name }
func (c categorizedCheck) Category() runtests.FailureCategory { return c.category }
func (c categorizedCheck) InfraDomain() runtests.InfraDomain  { return c.infraDomain }
func (c categorizedCheck) IsFlake() bool                      { return c.isFlake }
func (c categorizedCheck) FailureReason() string              { return c.failureReason }

func TestRunChecks(t *testing.T) {
	falseCheck := alwaysFalseCheck{}
	outputsDir := t.TempDir()
	trueCheck := alwaysTrueCheck{outputsDir: outputsDir}
	flakeCheck := alwaysFlakeCheck{}
	infraFailCheck := infraFailureCheck{}
	infraFlakeCheck := categorizedCheck{
		name:        "infra_flake",
		category:    runtests.CategoryInfra,
		infraDomain: runtests.InfraDomainTools,
		isFlake:     true,
	}
	infraOrSystemFlakeCheck := categorizedCheck{
		name:     "infra_or_system_flake",
		category: runtests.CategoryInfraOrSystem,
		isFlake:  true,
	}
	systemOrTestFlakeCheck := categorizedCheck{
		name:     "system_or_test_flake",
		category: runtests.CategorySystemOrTest,
		isFlake:  true,
	}
	systemOrTestFatalCheck := categorizedCheck{
		name:          "system_or_test_fatal",
		category:      runtests.CategorySystemOrTest,
		failureReason: "  assertion failed  \n",
	}
	infraDomainCheck := categorizedCheck{
		name:          "infra_domain",
		category:      runtests.CategoryInfra,
		infraDomain:   runtests.InfraDomainEnvironment,
		failureReason: "invalid boot config",
	}

	tests := []struct {
		name            string
		checks          []FailureModeCheck
		want            []runtests.TestDetails
		wantFailureMode *runtests.FailureModeSummary
	}{
		{
			name:   "no_matching_checks",
			checks: []FailureModeCheck{falseCheck},
			want:   nil,
			wantFailureMode: &runtests.FailureModeSummary{
				Result:   runtests.FailureModePass,
				Failures: []runtests.CheckFailure{},
			},
		},
		{
			name: "mixed_checks",
			checks: []FailureModeCheck{
				flakeCheck, falseCheck, trueCheck, infraFailCheck,
			},
			want: []runtests.TestDetails{
				{
					Name:                 checkTestNamePrefix + flakeCheck.Name(),
					Status:               runtests.TestFailure,
					IsTestingFailureMode: true,
					TestResult:           runtests.TestResult{OutputFiles: []string{debugPathForCheck(flakeCheck)}},
				},
				{
					Name:                 checkTestNamePrefix + flakeCheck.Name(),
					Status:               runtests.TestSuccess,
					IsTestingFailureMode: true,
				},
				{
					Name:                 checkTestNamePrefix + trueCheck.Name(),
					Status:               runtests.TestFailure,
					IsTestingFailureMode: true,
					TestResult:           runtests.TestResult{OutputFiles: []string{debugPathForCheck(trueCheck)}},
				},
			},
			wantFailureMode: &runtests.FailureModeSummary{
				Name:   trueCheck.Name(),
				Result: runtests.FailureModeFail,
				Failures: []runtests.CheckFailure{
					{
						Name:        flakeCheck.Name(),
						Result:      runtests.FailureModeFlaky,
						OutputFiles: []string{debugPathForCheck(flakeCheck)},
					},
					{
						Name:        trueCheck.Name(),
						Result:      runtests.FailureModeFail,
						OutputFiles: []string{debugPathForCheck(trueCheck), "true.txt"},
					},
				},
			},
		},
		{
			name:   "infra_failure_check",
			checks: []FailureModeCheck{infraFailCheck},
			want: []runtests.TestDetails{
				{
					Name:                 checkTestNamePrefix + infraFailCheck.Name(),
					Status:               runtests.TestInfraFailure,
					IsTestingFailureMode: true,
					TestResult:           runtests.TestResult{OutputFiles: []string{debugPathForCheck(infraFailCheck)}},
				},
			},
			wantFailureMode: &runtests.FailureModeSummary{
				Name:     infraFailCheck.Name(),
				Category: runtests.CategoryInfra,
				Result:   runtests.FailureModeFail,
				Infra:    nil,
				Failures: []runtests.CheckFailure{
					{
						Name:        infraFailCheck.Name(),
						Result:      runtests.FailureModeFail,
						Category:    runtests.CategoryInfra,
						OutputFiles: []string{debugPathForCheck(infraFailCheck)},
					},
				},
			},
		},
		{
			name:   "fatal_check_strictly_determines_category_over_earlier_infra_flake",
			checks: []FailureModeCheck{infraFlakeCheck, systemOrTestFatalCheck},
			want: []runtests.TestDetails{
				{
					Name:                 checkTestNamePrefix + infraFlakeCheck.Name(),
					Status:               runtests.TestInfraFailure,
					IsTestingFailureMode: true,
					TestResult:           runtests.TestResult{OutputFiles: []string{debugPathForCheck(infraFlakeCheck)}},
				},
				{
					Name:                 checkTestNamePrefix + infraFlakeCheck.Name(),
					Status:               runtests.TestSuccess,
					IsTestingFailureMode: true,
				},
				{
					Name:                 checkTestNamePrefix + systemOrTestFatalCheck.Name(),
					Status:               runtests.TestFailure,
					IsTestingFailureMode: true,
					TestResult: runtests.TestResult{
						OutputFiles:   []string{debugPathForCheck(systemOrTestFatalCheck)},
						FailureReason: runtests.FailureReasonFromMessage("assertion failed"),
					},
				},
			},
			wantFailureMode: &runtests.FailureModeSummary{
				Name:     systemOrTestFatalCheck.Name(),
				Category: runtests.CategorySystemOrTest,
				Result:   runtests.FailureModeFail,
				Failures: []runtests.CheckFailure{
					{
						Name:        infraFlakeCheck.Name(),
						Result:      runtests.FailureModeFlaky,
						Category:    runtests.CategoryInfra,
						Infra:       &runtests.InfraDetails{Domain: runtests.InfraDomainTools},
						OutputFiles: []string{debugPathForCheck(infraFlakeCheck)},
					},
					{
						Name:           systemOrTestFatalCheck.Name(),
						Result:         runtests.FailureModeFail,
						FailureMessage: "assertion failed",
						Category:       runtests.CategorySystemOrTest,
						OutputFiles:    []string{debugPathForCheck(systemOrTestFatalCheck)},
					},
				},
			},
		},
		{
			name:   "flake_only_category_precedence",
			checks: []FailureModeCheck{systemOrTestFlakeCheck, infraOrSystemFlakeCheck, flakeCheck},
			want: []runtests.TestDetails{
				{
					Name:                 checkTestNamePrefix + systemOrTestFlakeCheck.Name(),
					Status:               runtests.TestFailure,
					IsTestingFailureMode: true,
					TestResult:           runtests.TestResult{OutputFiles: []string{debugPathForCheck(systemOrTestFlakeCheck)}},
				},
				{
					Name:                 checkTestNamePrefix + systemOrTestFlakeCheck.Name(),
					Status:               runtests.TestSuccess,
					IsTestingFailureMode: true,
				},
				{
					Name:                 checkTestNamePrefix + infraOrSystemFlakeCheck.Name(),
					Status:               runtests.TestFailure,
					IsTestingFailureMode: true,
					TestResult:           runtests.TestResult{OutputFiles: []string{debugPathForCheck(infraOrSystemFlakeCheck)}},
				},
				{
					Name:                 checkTestNamePrefix + infraOrSystemFlakeCheck.Name(),
					Status:               runtests.TestSuccess,
					IsTestingFailureMode: true,
				},
				{
					Name:                 checkTestNamePrefix + flakeCheck.Name(),
					Status:               runtests.TestFailure,
					IsTestingFailureMode: true,
					TestResult:           runtests.TestResult{OutputFiles: []string{debugPathForCheck(flakeCheck)}},
				},
				{
					Name:                 checkTestNamePrefix + flakeCheck.Name(),
					Status:               runtests.TestSuccess,
					IsTestingFailureMode: true,
				},
			},
			wantFailureMode: &runtests.FailureModeSummary{
				Name:     infraOrSystemFlakeCheck.Name(),
				Category: runtests.CategoryInfraOrSystem,
				Result:   runtests.FailureModeFlaky,
				Failures: []runtests.CheckFailure{
					{
						Name:        systemOrTestFlakeCheck.Name(),
						Result:      runtests.FailureModeFlaky,
						Category:    runtests.CategorySystemOrTest,
						OutputFiles: []string{debugPathForCheck(systemOrTestFlakeCheck)},
					},
					{
						Name:        infraOrSystemFlakeCheck.Name(),
						Result:      runtests.FailureModeFlaky,
						Category:    runtests.CategoryInfraOrSystem,
						OutputFiles: []string{debugPathForCheck(infraOrSystemFlakeCheck)},
					},
					{
						Name:        flakeCheck.Name(),
						Result:      runtests.FailureModeFlaky,
						OutputFiles: []string{debugPathForCheck(flakeCheck)},
					},
				},
			},
		},
		{
			name:   "infra_with_domain",
			checks: []FailureModeCheck{infraDomainCheck},
			want: []runtests.TestDetails{
				{
					Name:                 checkTestNamePrefix + infraDomainCheck.Name(),
					Status:               runtests.TestInfraFailure,
					IsTestingFailureMode: true,
					TestResult: runtests.TestResult{
						OutputFiles:   []string{debugPathForCheck(infraDomainCheck)},
						FailureReason: runtests.FailureReasonFromMessage("invalid boot config"),
					},
				},
			},
			wantFailureMode: &runtests.FailureModeSummary{
				Name:     infraDomainCheck.Name(),
				Category: runtests.CategoryInfra,
				Result:   runtests.FailureModeFail,
				Infra: &runtests.InfraDetails{
					Domain: runtests.InfraDomainEnvironment,
				},
				Failures: []runtests.CheckFailure{
					{
						Name:           infraDomainCheck.Name(),
						Result:         runtests.FailureModeFail,
						FailureMessage: "invalid boot config",
						Category:       runtests.CategoryInfra,
						Infra: &runtests.InfraDetails{
							Domain: runtests.InfraDomainEnvironment,
						},
						OutputFiles: []string{debugPathForCheck(infraDomainCheck)},
					},
				},
			},
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			if test.name == "mixed_checks" {
				for _, of := range trueCheck.OutputFiles() {
					test.want[2].OutputFiles = append(test.want[2].OutputFiles, filepath.Base(of))
				}
			}
			startTime := time.Now()

			got, gotFailureMode, err := RunChecks(test.checks, nil, outputsDir)
			if err != nil {
				t.Error("RunChecks() failed with:", err)
			}
			for i, td := range got {
				if td.StartTime.Sub(startTime) < 0 {
					t.Errorf("start time should be later than %v, got %v", startTime, td.StartTime)
				}
				// Since the start time and duration are based on the current time, we should
				// set those values to the default values so that we don't check them when
				// comparing the actual and expected test details.
				var defaultTime time.Time
				got[i].StartTime = defaultTime
				got[i].DurationMillis = 0
				for _, outputFile := range td.OutputFiles {
					// RunChecks() is only responsible for writing the debug text to a file.
					if outputFile != test.want[i].OutputFiles[0] {
						continue
					}
					if _, err := os.Stat(filepath.Join(outputsDir, outputFile)); err != nil {
						t.Errorf("failed to stat OutputFile %s: %v", outputFile, err)
					}
				}
			}
			if diff := cmp.Diff(test.want, got, cmpopts.EquateEmpty()); diff != "" {
				t.Errorf("RunChecks() returned unexpected tests (-want +got):\n%s", diff)
			}
			if diff := cmp.Diff(test.wantFailureMode, gotFailureMode); diff != "" {
				t.Errorf("RunChecks() returned unexpected failureMode (-want +got):\n%s", diff)
			}
		})
	}
}

type syntheticCheck struct {
	baseCheck
}

func (c syntheticCheck) Check(*TestingOutputs) bool {
	return true
}

func (c syntheticCheck) Name() string {
	return "synthetic_check"
}

func (c syntheticCheck) EmitSyntheticTestCase() bool {
	return true
}

func (c syntheticCheck) FailureReason() string {
	return "synthetic failure"
}

func (c syntheticCheck) Category() runtests.FailureCategory {
	return ""
}

type targetedCheck struct {
	syntheticCheck
	testName string
}

func (c targetedCheck) TestName() string {
	return c.testName
}

func TestRunChecks_TargetedSyntheticTestCase(t *testing.T) {
	summary := runtests.TestSummary{
		Tests: []runtests.TestDetails{
			{
				Name:   "passing_test",
				Status: runtests.TestSuccess,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{},
				},
			},
			{
				Name:   "failing_test_1",
				Status: runtests.TestFailure,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{},
				},
			},
			{
				Name:   "failing_test_2",
				Status: runtests.TestFailure,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{},
				},
			},
		},
	}
	to := TestingOutputs{
		TestSummary: &summary,
	}
	outputsDir := t.TempDir()

	// This check should only be attributed to "failing_test_1".
	check := targetedCheck{testName: "failing_test_1"}

	_, _, err := RunChecks([]FailureModeCheck{check}, &to, outputsDir)
	if err != nil {
		t.Fatalf("RunChecks() failed: %v", err)
	}

	// Passing test should have NO synthetic case.
	if got := len(summary.Tests[0].Cases); got != 0 {
		t.Errorf("summary.Tests[0].Cases length = %d, want 0", got)
	}

	// failing_test_1 should have ONE synthetic case (Targeted attribution).
	if got := len(summary.Tests[1].Cases); got != 1 {
		t.Errorf("summary.Tests[1].Cases length = %d, want 1", got)
	}

	// failing_test_2 should have ZERO synthetic cases.
	if got := len(summary.Tests[2].Cases); got != 0 {
		t.Errorf("summary.Tests[2].Cases length = %d, want 0", got)
	}
}

func TestRunChecks_GlobalSyntheticTestCase(t *testing.T) {
	summary := runtests.TestSummary{
		Tests: []runtests.TestDetails{
			{
				Name:   "passing_test",
				Status: runtests.TestSuccess,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{},
				},
			},
			{
				Name:   "failing_test_1",
				Status: runtests.TestFailure,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{},
				},
			},
			{
				Name:   "failing_test_2",
				Status: runtests.TestFailure,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{
							CaseName:      "failing_test_2_test-case-name",
							Status:        runtests.TestFailure,
							FailureReason: runtests.FailureReasonFromMessage("failing_test_2_test-case-failure-reason"),
						},
					},
				},
			},
		},
	}
	to := TestingOutputs{
		TestSummary: &summary,
	}
	outputsDir := t.TempDir()
	check := syntheticCheck{}

	_, _, err := RunChecks([]FailureModeCheck{check}, &to, outputsDir)
	if err != nil {
		t.Fatalf("RunChecks() failed: %v", err)
	}

	// Passing test should have NO synthetic case.
	if got := len(summary.Tests[0].Cases); got != 0 {
		t.Errorf("summary.Tests[0].Cases length = %d, want 0", got)
	}

	// Failing tests with no test cases should have exactly ONE synthetic case.
	if got := len(summary.Tests[1].Cases); got != 1 {
		t.Errorf("summary.Tests[1].Cases length = %d, want 1", got)
	} else {
		tc := summary.Tests[1].Cases[0]
		if tc.SuiteName != "tefmocheck" {
			t.Errorf("TestCase.SuiteName = %q, want %q", tc.SuiteName, "tefmocheck")
		}
		if tc.CaseName != check.Name() {
			t.Errorf("TestCase.CaseName = %q, want %q", tc.CaseName, check.Name())
		}
		if tc.FailureReason == nil || len(tc.FailureReason.Errors) == 0 || tc.FailureReason.Errors[0].Message != check.FailureReason() {
			t.Errorf("TestCase.FailureReason = %v, want error message %q", tc.FailureReason, check.FailureReason())
		}
	}

	// Failing tests with test cases should have exactly ONE synthetic case (one more test case than before).
	if got := len(summary.Tests[2].Cases); got != 2 {
		t.Errorf("summary.Tests[2].Cases length = %d, want 2", got)
	} else {
		tc := summary.Tests[2].Cases[1] // The last test case is the synthetic one.
		if tc.SuiteName != "tefmocheck" {
			t.Errorf("TestCase.SuiteName = %q, want %q", tc.SuiteName, "tefmocheck")
		}
		if tc.CaseName != check.Name() {
			t.Errorf("TestCase.CaseName = %q, want %q", tc.CaseName, check.Name())
		}
		if tc.FailureReason == nil || len(tc.FailureReason.Errors) == 0 || tc.FailureReason.Errors[0].Message != check.FailureReason() {
			t.Errorf("TestCase.FailureReason = %v, want error message %q", tc.FailureReason, check.FailureReason())
		}
	}
}

func TestRunChecks_TargetedSyntheticTestCase_NotFound(t *testing.T) {
	summary := runtests.TestSummary{
		Tests: []runtests.TestDetails{
			{
				Name:   "failing_test_1",
				Status: runtests.TestFailure,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{},
				},
			},
			{
				Name:   "passing_test",
				Status: runtests.TestSuccess,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{},
				},
			},
		},
	}
	to := TestingOutputs{
		TestSummary: &summary,
	}
	outputsDir := t.TempDir()

	t.Run("not_in_summary", func(t *testing.T) {
		check := targetedCheck{testName: "non_existent_test"}
		var buf bytes.Buffer
		log.SetOutput(&buf)
		defer log.SetOutput(os.Stderr)

		_, _, err := RunChecks([]FailureModeCheck{check}, &to, outputsDir)
		if err != nil {
			t.Fatalf("RunChecks() failed: %v", err)
		}
		wantLog := "Warning: targeted check synthetic_check attributed to test \"non_existent_test\" but test not found in summary"
		if !strings.Contains(buf.String(), wantLog) {
			t.Errorf("Log output %q does not contain expected warning %q", buf.String(), wantLog)
		}
	})

	t.Run("passing_test_in_summary", func(t *testing.T) {
		check := targetedCheck{testName: "passing_test"}
		var buf bytes.Buffer
		log.SetOutput(&buf)
		defer log.SetOutput(os.Stderr)

		_, _, err := RunChecks([]FailureModeCheck{check}, &to, outputsDir)
		if err != nil {
			t.Fatalf("RunChecks() failed: %v", err)
		}
		wantLog := "Warning: targeted check synthetic_check attributed to test \"passing_test\" but test not found in summary"
		if !strings.Contains(buf.String(), wantLog) {
			t.Errorf("Log output %q does not contain expected warning %q", buf.String(), wantLog)
		}
	})
}

type mockCheck struct {
	baseCheck
	name                  string
	testName              string
	failureReason         string
	emitSyntheticTestCase bool
	skipTopLevelTest      bool
	isFlake               bool
}

func (c mockCheck) Name() string {
	if c.name != "" {
		return c.name
	}
	return "test_check"
}

func (c mockCheck) TestName() string                   { return c.testName }
func (c mockCheck) FailureReason() string              { return c.failureReason }
func (c mockCheck) EmitSyntheticTestCase() bool        { return c.emitSyntheticTestCase }
func (c mockCheck) EmitTopLevelTest() bool             { return !c.skipTopLevelTest }
func (c mockCheck) IsFlake() bool                      { return c.isFlake }
func (c mockCheck) Category() runtests.FailureCategory { return "" }

func TestRunChecks_TargetedEnrichment(t *testing.T) {
	outputsDir := t.TempDir()

	preexistingErr := &runtests.FailureReasonError{Message: "pre-existing error"}
	summary := runtests.TestSummary{
		Tests: []runtests.TestDetails{
			{
				Name:   "targeted_failing_test",
				Status: runtests.TestFailure,
				TestResult: runtests.TestResult{
					FailureReason: &runtests.FailureReason{
						Errors: []*runtests.FailureReasonError{preexistingErr},
					},
					Cases: []runtests.TestCaseResult{
						{
							CaseName: "failed_case_1",
							Status:   runtests.TestFailure,
							FailureReason: &runtests.FailureReason{
								Errors: []*runtests.FailureReasonError{preexistingErr},
							},
						},
						{
							CaseName: "failed_case_2",
							Status:   runtests.TestFailure,
							FailureReason: &runtests.FailureReason{
								Errors: []*runtests.FailureReasonError{preexistingErr},
							},
						},
						{CaseName: "passed_case", Status: runtests.TestSuccess},
					},
				},
			},
			{
				Name:   "sibling_failing_test",
				Status: runtests.TestFailure,
				TestResult: runtests.TestResult{
					FailureReason: &runtests.FailureReason{
						Errors: []*runtests.FailureReasonError{preexistingErr},
					},
					Cases: []runtests.TestCaseResult{
						{
							CaseName: "sibling_failed_case",
							Status:   runtests.TestFailure,
							FailureReason: &runtests.FailureReason{
								Errors: []*runtests.FailureReasonError{preexistingErr},
							},
						},
					},
				},
			},
			{
				Name:       "passing_test",
				Status:     runtests.TestSuccess,
				TestResult: runtests.TestResult{Cases: []runtests.TestCaseResult{{CaseName: "sibling_passed_case", Status: runtests.TestSuccess}}},
			},
		},
	}
	check := mockCheck{
		name:          "targeted_check",
		testName:      "targeted_failing_test",
		failureReason: "fake failure reason",
	}
	wantErrMsg := check.FailureReason()

	if _, _, err := RunChecks([]FailureModeCheck{check}, &TestingOutputs{TestSummary: &summary}, outputsDir); err != nil {
		t.Fatalf("RunChecks() failed: %v", err)
	}

	// Verify targeted top-level test gets enriched while preserving pre-existing error.
	target := &summary.Tests[0]
	if len(target.Cases) != 3 {
		t.Errorf("len(target.Cases) = %d, want 3", len(target.Cases))
	}
	if target.FailureReason == nil || len(target.FailureReason.Errors) != 2 || target.FailureReason.Errors[0] != preexistingErr || target.FailureReason.Errors[1].Message != wantErrMsg {
		t.Fatalf("target.FailureReason = %+v, want pre-existing error preserved at [0] and %q at [1]", target.FailureReason, wantErrMsg)
	}

	// Verify targeted test's failing test cases get enriched while preserving pre-existing error.
	for caseIdx, failedCase := range []*runtests.TestCaseResult{&target.Cases[0], &target.Cases[1]} {
		if failedCase.FailureReason == nil || len(failedCase.FailureReason.Errors) != 2 || failedCase.FailureReason.Errors[0] != preexistingErr || failedCase.FailureReason.Errors[1].Message != wantErrMsg {
			t.Fatalf("target.Cases[%d].FailureReason = %+v, want pre-existing error preserved at [0] and %q at [1]", caseIdx, failedCase.FailureReason, wantErrMsg)
		}
	}

	// Passing tests/test cases, as well as non-targeted tests, should not be enriched.
	if target.Cases[2].FailureReason != nil {
		t.Errorf("passing case FailureReason = %+v, want nil", target.Cases[2].FailureReason)
	}
	if sibling := &summary.Tests[1]; sibling.FailureReason == nil || len(sibling.FailureReason.Errors) != 1 || sibling.FailureReason.Errors[0] != preexistingErr {
		t.Errorf("sibling failing test FailureReason = %+v, want only pre-existing error", sibling.FailureReason)
	}
	if siblingCase := &summary.Tests[1].Cases[0]; siblingCase.FailureReason == nil || len(siblingCase.FailureReason.Errors) != 1 || siblingCase.FailureReason.Errors[0] != preexistingErr {
		t.Errorf("sibling failing case FailureReason = %+v, want only pre-existing error", siblingCase.FailureReason)
	}
	if summary.Tests[2].FailureReason != nil || summary.Tests[2].Cases[0].FailureReason != nil {
		t.Errorf("sibling passing test modified unexpectedly")
	}

	// Test warning when the targeted test is not found or passing (doesn't have a failure status).
	t.Run("not_found_or_passing", func(t *testing.T) {
		tests := []struct {
			name     string
			testName string
		}{
			{name: "not_in_summary", testName: "non_existent_test"},
			{name: "passing_test_in_summary", testName: "passing_test"},
		}

		for _, tc := range tests {
			t.Run(tc.name, func(t *testing.T) {
				summary := runtests.TestSummary{Tests: []runtests.TestDetails{
					{Name: "failing_test", Status: runtests.TestFailure},
					{Name: "passing_test", Status: runtests.TestSuccess},
				}}
				to := TestingOutputs{TestSummary: &summary}
				check := mockCheck{name: "warning_check", testName: tc.testName}
				var buf bytes.Buffer
				log.SetOutput(&buf)
				defer log.SetOutput(os.Stderr)

				if _, _, err := RunChecks([]FailureModeCheck{check}, &to, outputsDir); err != nil {
					t.Fatalf("RunChecks() failed: %v", err)
				}
				wantLog := fmt.Sprintf("Warning: targeted check %s attributed to test %q but test not found in summary", check.Name(), tc.testName)
				if got := strings.Count(buf.String(), wantLog); got != 1 {
					t.Errorf("Log output contained %d occurrences of %q, want 1. Full log: %q", got, wantLog, buf.String())
				}

				// No test should receive a FailureReason.
				if summary.Tests[0].FailureReason != nil || summary.Tests[1].FailureReason != nil {
					t.Errorf("expected no FailureReason to be enriched when target was not found or passing")
				}
			})
		}
	})
}

func TestRunChecks_GlobalEnrichment(t *testing.T) {
	outputsDir := t.TempDir()

	preexistingErr := &runtests.FailureReasonError{Message: "pre-existing error"}
	summary := runtests.TestSummary{
		Tests: []runtests.TestDetails{
			{
				Name:   "failing_test_mixed_cases",
				Status: runtests.TestFailure,
				TestResult: runtests.TestResult{
					FailureReason: &runtests.FailureReason{
						Errors: []*runtests.FailureReasonError{preexistingErr},
					},
					Cases: []runtests.TestCaseResult{
						{
							CaseName: "failed_case",
							Status:   runtests.TestFailure,
							FailureReason: &runtests.FailureReason{
								Errors: []*runtests.FailureReasonError{preexistingErr},
							},
						},
						{
							CaseName: "exonerated_case",
							Status:   runtests.TestExonerated,
							FailureReason: &runtests.FailureReason{
								Errors: []*runtests.FailureReasonError{preexistingErr},
							},
						},
						{CaseName: "passed_case", Status: runtests.TestSuccess},
						{CaseName: "skipped_case", Status: runtests.TestSkipped},
					},
				},
			},
			{
				Name:   "failing_test_without_preexisting_error",
				Status: runtests.TestFailure,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{
							CaseName: "failed_case",
							Status:   runtests.TestFailure,
						},
					},
				},
			},
			{
				Name:       "passing_test",
				Status:     runtests.TestSuccess,
				TestResult: runtests.TestResult{Cases: []runtests.TestCaseResult{{CaseName: "passed_case", Status: runtests.TestSuccess}}},
			},
		},
	}

	check1 := mockCheck{name: "global_check_1", failureReason: "global failure reason 1"}
	check2 := mockCheck{name: "global_check_2", failureReason: "global failure reason 2"}

	got, gotFailureMode, err := RunChecks([]FailureModeCheck{check1, check2}, &TestingOutputs{TestSummary: &summary}, outputsDir)
	if err != nil {
		t.Fatalf("RunChecks() failed: %v", err)
	}
	if len(got) != 1 || got[0].Name != checkTestNamePrefix+check1.Name() {
		t.Errorf("RunChecks() returned top-level tests %+v, want only %q", got, checkTestNamePrefix+check1.Name())
	}
	wantFailureMode := &runtests.FailureModeSummary{
		Name:   check1.Name(),
		Result: runtests.FailureModeFail,
		Failures: []runtests.CheckFailure{
			{
				Name:           check1.Name(),
				Result:         runtests.FailureModeFail,
				FailureMessage: check1.FailureReason(),
				OutputFiles:    []string{debugPathForCheck(check1)},
			},
		},
	}
	if diff := cmp.Diff(wantFailureMode, gotFailureMode); diff != "" {
		t.Errorf("RunChecks() returned unexpected failureMode (-want +got):\n%s", diff)
	}

	// 1. failing_test_mixed_cases: top-level test and both failing cases preserve pre-existing error at index 0 and append both check errors.
	t0 := &summary.Tests[0]
	if len(t0.Cases) != 4 {
		t.Errorf("len(t0.Cases) = %d, want 4", len(t0.Cases))
	}
	wantErrors := []*runtests.FailureReasonError{
		preexistingErr,
		{Message: check1.FailureReason()},
		{Message: check2.FailureReason()},
	}
	if t0.FailureReason == nil {
		t.Errorf("t0.FailureReason = nil, want %+v", wantErrors)
	} else if diff := cmp.Diff(wantErrors, t0.FailureReason.Errors); diff != "" {
		t.Errorf("t0.FailureReason.Errors diff (-want +got):\n%s", diff)
	}
	for i, tc := range t0.Cases[:2] {
		if tc.FailureReason == nil {
			t.Errorf("t0.Cases[%d].FailureReason = nil, want %+v", i, wantErrors)
		} else if diff := cmp.Diff(wantErrors, tc.FailureReason.Errors); diff != "" {
			t.Errorf("t0.Cases[%d].FailureReason.Errors diff (-want +got):\n%s", i, diff)
		}
	}
	// Passed_case and skipped_case are not enriched.
	if t0.Cases[2].FailureReason != nil || t0.Cases[3].FailureReason != nil {
		t.Errorf("t0 non-failing cases enriched unexpectedly")
	}

	// 2. failing_test_without_preexisting_error: top-level test and case without pre-existing FailureReason remain nil.
	t1 := &summary.Tests[1]
	if len(t1.Cases) != 1 {
		t.Errorf("len(t1.Cases) = %d, want 1", len(t1.Cases))
	}
	if t1.FailureReason != nil {
		t.Errorf("t1.FailureReason = %+v, want nil", t1.FailureReason)
	}
	if tc := &t1.Cases[0]; tc.FailureReason != nil {
		t.Errorf("t1.Cases[0].FailureReason = %+v, want nil", tc.FailureReason)
	}

	// 3. passing_test remains untouched.
	t2 := &summary.Tests[2]
	if t2.FailureReason != nil || t2.Cases[0].FailureReason != nil {
		t.Errorf("summary.Tests[2] passing test enriched unexpectedly")
	}
	if len(t2.Cases) != 1 {
		t.Errorf("len(summary.Tests[2].Cases) = %d, want 1", len(t2.Cases))
	}
}

func TestRunChecks_EmptyFailureReasonNotEnriched(t *testing.T) {
	outputsDir := t.TempDir()
	preexistingErr := &runtests.FailureReasonError{Message: "pre-existing error"}
	summary := runtests.TestSummary{
		Tests: []runtests.TestDetails{
			{
				Name:   "failing_test",
				Status: runtests.TestFailure,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{
							CaseName: "failed_case",
							Status:   runtests.TestFailure,
							FailureReason: &runtests.FailureReason{
								Errors: []*runtests.FailureReasonError{preexistingErr},
							},
						},
					},
				},
			},
		},
	}

	// Check with empty FailureReason() (inheriting baseCheck.FailureReason()).
	check := mockCheck{name: "empty_reason_check", failureReason: ""}
	if _, _, err := RunChecks([]FailureModeCheck{check}, &TestingOutputs{TestSummary: &summary}, outputsDir); err != nil {
		t.Fatalf("RunChecks() failed: %v", err)
	}

	if summary.Tests[0].FailureReason != nil {
		t.Errorf("top-level FailureReason = %+v, want nil", summary.Tests[0].FailureReason)
	}
	if got := summary.Tests[0].Cases[0].FailureReason.Errors; len(got) != 1 || got[0] != preexistingErr {
		t.Errorf("case FailureReason.Errors = %+v, want [%+v]", got, preexistingErr)
	}
}

type exonerationCheck struct {
	syntheticCheck
	testName string
}

func (c exonerationCheck) Name() string {
	return "exoneration_check"
}

func (c exonerationCheck) IsExoneration() bool {
	return true
}

func (c exonerationCheck) TestName() string {
	return c.testName
}

func TestRunChecks_Exoneration(t *testing.T) {
	summary := runtests.TestSummary{
		Tests: []runtests.TestDetails{
			{
				Name:   "failing_test",
				Status: runtests.TestFailure,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{
							CaseName: "failed_case",
							Status:   runtests.TestFailure,
						},
						{
							CaseName: "passed_case",
							Status:   runtests.TestSuccess,
						},
					},
				},
			},
		},
	}
	to := TestingOutputs{
		TestSummary: &summary,
	}
	outputsDir := t.TempDir()
	check := exonerationCheck{testName: "failing_test"}

	got, gotFailureMode, err := RunChecks([]FailureModeCheck{check}, &to, outputsDir)
	if err != nil {
		t.Fatalf("RunChecks() failed: %v", err)
	}

	// No synthetic tests should be returned for exoneration, and failure_mode should indicate pass.
	if len(got) != 0 {
		t.Fatalf("RunChecks() returned %d tests, want 0", len(got))
	}
	wantFailureMode := &runtests.FailureModeSummary{
		Result:   runtests.FailureModePass,
		Failures: []runtests.CheckFailure{},
	}
	if diff := cmp.Diff(wantFailureMode, gotFailureMode); diff != "" {
		t.Fatalf("RunChecks() returned unexpected failureMode (-want +got):\n%s", diff)
	}

	// The actual test status should be updated to TestExonerated.
	if summary.Tests[0].Status != runtests.TestExonerated {
		t.Errorf("summary.Tests[0].Status = %v, want %v", summary.Tests[0].Status, runtests.TestExonerated)
	}

	// The failed test case status should be updated to TestExonerated.
	if summary.Tests[0].Cases[0].Status != runtests.TestExonerated {
		t.Errorf("summary.Tests[0].Cases[0].Status = %v, want %v", summary.Tests[0].Cases[0].Status, runtests.TestExonerated)
	}

	// The passed test case status should remain TestSuccess.
	if summary.Tests[0].Cases[1].Status != runtests.TestSuccess {
		t.Errorf("summary.Tests[0].Cases[1].Status = %v, want %v", summary.Tests[0].Cases[1].Status, runtests.TestSuccess)
	}

	// No synthetic test case should be added.
	if len(summary.Tests[0].Cases) != 2 {
		t.Fatalf("len(summary.Tests[0].Cases) = %d, want 2", len(summary.Tests[0].Cases))
	}

	t.Run("after_non_exoneration_check", func(t *testing.T) {
		summary := runtests.TestSummary{
			Tests: []runtests.TestDetails{
				{
					Name:   "failing_test",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								CaseName: "failed_case",
								Status:   runtests.TestFailure,
							},
							{
								CaseName: "passed_case",
								Status:   runtests.TestSuccess,
							},
						},
					},
				},
			},
		}
		to := TestingOutputs{
			TestSummary: &summary,
		}
		nonExonerationCheck := mockCheck{name: "first_failure_check", failureReason: "first failure"}
		exonCheck := exonerationCheck{testName: "failing_test"}

		got, gotFailureMode, err := RunChecks([]FailureModeCheck{nonExonerationCheck, exonCheck}, &to, outputsDir)
		if err != nil {
			t.Fatalf("RunChecks() failed: %v", err)
		}

		// The non-exoneration check should still emit its top-level synthetic test and failure_mode.
		if len(got) != 1 || got[0].Name != checkTestNamePrefix+nonExonerationCheck.Name() {
			t.Fatalf("RunChecks() returned %+v, want only %q", got, checkTestNamePrefix+nonExonerationCheck.Name())
		}
		wantFailureMode := &runtests.FailureModeSummary{
			Name:   nonExonerationCheck.Name(),
			Result: runtests.FailureModeFail,
			Failures: []runtests.CheckFailure{
				{
					Name:           nonExonerationCheck.Name(),
					Result:         runtests.FailureModeFail,
					FailureMessage: nonExonerationCheck.FailureReason(),
					OutputFiles:    []string{debugPathForCheck(nonExonerationCheck)},
				},
			},
		}
		if diff := cmp.Diff(wantFailureMode, gotFailureMode); diff != "" {
			t.Fatalf("RunChecks() returned unexpected failureMode (-want +got):\n%s", diff)
		}

		// The subsequent exoneration check should still exonerate the test and its failing case.
		if summary.Tests[0].Status != runtests.TestExonerated {
			t.Errorf("summary.Tests[0].Status = %v, want %v", summary.Tests[0].Status, runtests.TestExonerated)
		}
		if summary.Tests[0].Cases[0].Status != runtests.TestExonerated {
			t.Errorf("summary.Tests[0].Cases[0].Status = %v, want %v", summary.Tests[0].Cases[0].Status, runtests.TestExonerated)
		}
		if summary.Tests[0].Cases[1].Status != runtests.TestSuccess {
			t.Errorf("summary.Tests[0].Cases[1].Status = %v, want %v", summary.Tests[0].Cases[1].Status, runtests.TestSuccess)
		}
	})
	t.Run("synthetic_case_not_emitted_on_exonerated_test", func(t *testing.T) {
		summary := runtests.TestSummary{
			Tests: []runtests.TestDetails{
				{
					Name:   "exonerated_test",
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								CaseName: "exonerated_case",
								Status:   runtests.TestExonerated,
							},
						},
					},
				},
				{
					Name:   "failing_test",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								CaseName: "failed_case",
								Status:   runtests.TestFailure,
							},
						},
					},
				},
			},
		}
		to := TestingOutputs{TestSummary: &summary}
		targeted := mockCheck{
			name:                  "targeted_synth",
			testName:              "exonerated_test",
			failureReason:         "targeted reason",
			emitSyntheticTestCase: true,
		}
		var buf bytes.Buffer
		log.SetOutput(&buf)
		defer log.SetOutput(os.Stderr)
		if _, _, err := RunChecks([]FailureModeCheck{targeted}, &to, outputsDir); err != nil {
			t.Fatalf("RunChecks() failed: %v", err)
		}
		if strings.Contains(buf.String(), "test not found in summary") {
			t.Errorf("unexpected missing-test warning on exonerated test: %q", buf.String())
		}
		if got := len(summary.Tests[0].Cases); got != 1 {
			t.Errorf("len(exonerated_test.Cases) = %d, want 1 (no synthetic FAIL case)", got)
		}
		global := mockCheck{
			name:                  "global_synth",
			failureReason:         "global reason",
			emitSyntheticTestCase: true,
		}
		if _, _, err := RunChecks([]FailureModeCheck{global}, &to, outputsDir); err != nil {
			t.Fatalf("RunChecks() failed: %v", err)
		}
		if got := len(summary.Tests[0].Cases); got != 1 {
			t.Errorf("len(exonerated_test.Cases) after global check = %d, want 1", got)
		}
		if got := len(summary.Tests[1].Cases); got != 2 {
			t.Errorf("len(failing_test.Cases) after global check = %d, want 2", got)
		}
	})
}

func TestAllRegisteredChecksHaveValidCategory(t *testing.T) {
	yamlChecks, err := LoadChecksFromYAML(embeddedCheckConfigsYAML)
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %s", err)
	}

	allChecks := append(yamlChecks, DefaultChecks()...)
	if len(allChecks) == 0 {
		t.Fatal("expected non-empty registered checks list")
	}

	for _, c := range allChecks {
		t.Run(c.Name(), func(t *testing.T) {
			if c.Name() == "" {
				t.Errorf("check has empty Name()")
			}
			cat := c.Category()
			switch cat {
			case runtests.CategoryInfra, runtests.CategoryInfraOrSystem, runtests.CategorySystemOrTest:
				// Valid category.
			default:
				t.Errorf("check %q has invalid category %q; must be one of %q, %q, %q",
					c.Name(), cat, runtests.CategoryInfra, runtests.CategoryInfraOrSystem, runtests.CategorySystemOrTest)
			}

			domain := c.InfraDomain()
			switch domain {
			case "", runtests.InfraDomainTools, runtests.InfraDomainEnvironment:
				// Valid domain.
			default:
				t.Errorf("check %q has invalid infra_domain %q; must be %q or %q",
					c.Name(), domain, runtests.InfraDomainTools, runtests.InfraDomainEnvironment)
			}
			if domain != "" && cat != runtests.CategoryInfra {
				t.Errorf("check %q has infra_domain %q but category is %q (requires %q)",
					c.Name(), domain, cat, runtests.CategoryInfra)
			}
		})
	}
}

func TestRunChecks_NoTopLevelTest(t *testing.T) {
	newSummary := func() runtests.TestSummary {
		return runtests.TestSummary{
			Tests: []runtests.TestDetails{
				{
					Name:   "failing_test_1",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						FailureReason: runtests.FailureReasonFromMessage("pre-existing error 1"),
						Cases: []runtests.TestCaseResult{
							{
								CaseName:      "failed_case",
								Status:        runtests.TestFailure,
								FailureReason: runtests.FailureReasonFromMessage("pre-existing case error"),
							},
							{CaseName: "passed_case", Status: runtests.TestSuccess},
						},
					},
				},
				{
					Name:   "failing_test_2",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						FailureReason: runtests.FailureReasonFromMessage("pre-existing error 2"),
					},
				},
				{
					Name:   "failing_test_no_reason",
					Status: runtests.TestFailure,
				},
				{
					Name:   "passing_test",
					Status: runtests.TestSuccess,
				},
			},
		}
	}

	t.Run("only_enriches_failure_reasons", func(t *testing.T) {
		outputsDir := t.TempDir()
		summary := newSummary()
		globalCheck := mockCheck{
			name:             "global_no_top_level",
			failureReason:    "global extra context",
			skipTopLevelTest: true,
		}
		targetedCheck := mockCheck{
			name:             "targeted_no_top_level",
			testName:         "failing_test_1",
			failureReason:    "targeted extra context",
			skipTopLevelTest: true,
		}

		got, gotFailureMode, err := RunChecks([]FailureModeCheck{globalCheck, targetedCheck}, &TestingOutputs{TestSummary: &summary}, outputsDir)
		if err != nil {
			t.Fatalf("RunChecks() failed: %v", err)
		}
		if len(got) != 0 {
			t.Errorf("RunChecks() returned %d top-level tests (%+v), want 0", len(got), got)
		}
		wantFailureMode := &runtests.FailureModeSummary{
			Result:   runtests.FailureModePass,
			Failures: []runtests.CheckFailure{},
		}
		if diff := cmp.Diff(wantFailureMode, gotFailureMode); diff != "" {
			t.Errorf("RunChecks() returned unexpected failureMode (-want +got):\n%s", diff)
		}
		for _, c := range []FailureModeCheck{globalCheck, targetedCheck} {
			if _, err := os.Stat(filepath.Join(outputsDir, debugPathForCheck(c))); !os.IsNotExist(err) {
				t.Errorf("expected no debug file for %s, got stat err: %v", c.Name(), err)
			}
		}

		wantT0Errors := []*runtests.FailureReasonError{
			{Message: "pre-existing error 1"},
			{Message: globalCheck.FailureReason()},
			{Message: targetedCheck.FailureReason()},
		}
		if diff := cmp.Diff(wantT0Errors, summary.Tests[0].FailureReason.Errors); diff != "" {
			t.Errorf("failing_test_1 FailureReason.Errors diff (-want +got):\n%s", diff)
		}
		wantCaseErrors := []*runtests.FailureReasonError{
			{Message: "pre-existing case error"},
			{Message: globalCheck.FailureReason()},
			{Message: targetedCheck.FailureReason()},
		}
		if diff := cmp.Diff(wantCaseErrors, summary.Tests[0].Cases[0].FailureReason.Errors); diff != "" {
			t.Errorf("failing_test_1 failed_case FailureReason.Errors diff (-want +got):\n%s", diff)
		}
		if summary.Tests[0].Cases[1].FailureReason != nil {
			t.Errorf("passed_case FailureReason = %+v, want nil", summary.Tests[0].Cases[1].FailureReason)
		}

		wantT1Errors := []*runtests.FailureReasonError{
			{Message: "pre-existing error 2"},
			{Message: globalCheck.FailureReason()},
		}
		if diff := cmp.Diff(wantT1Errors, summary.Tests[1].FailureReason.Errors); diff != "" {
			t.Errorf("failing_test_2 FailureReason.Errors diff (-want +got):\n%s", diff)
		}
		if summary.Tests[2].FailureReason != nil {
			t.Errorf("failing_test_no_reason FailureReason = %+v, want nil", summary.Tests[2].FailureReason)
		}
		if summary.Tests[3].FailureReason != nil {
			t.Errorf("passing_test FailureReason = %+v, want nil", summary.Tests[3].FailureReason)
		}
	})

	t.Run("does_not_block_subsequent_top_level_check", func(t *testing.T) {
		outputsDir := t.TempDir()
		summary := newSummary()
		noTopLevel := mockCheck{
			name:             "no_top_level",
			failureReason:    "context only",
			skipTopLevelTest: true,
		}
		firstTopLevel := mockCheck{
			name:          "first_top_level",
			failureReason: "primary top-level failure",
		}
		secondTopLevel := mockCheck{
			name:          "second_top_level",
			failureReason: "secondary top-level failure",
		}

		got, gotFailureMode, err := RunChecks(
			[]FailureModeCheck{noTopLevel, firstTopLevel, secondTopLevel},
			&TestingOutputs{TestSummary: &summary},
			outputsDir,
		)
		if err != nil {
			t.Fatalf("RunChecks() failed: %v", err)
		}
		if len(got) != 1 || got[0].Name != checkTestNamePrefix+firstTopLevel.Name() {
			t.Fatalf("RunChecks() returned top-level tests %+v, want only %q", got, checkTestNamePrefix+firstTopLevel.Name())
		}
		wantFailureMode := &runtests.FailureModeSummary{
			Name:   firstTopLevel.Name(),
			Result: runtests.FailureModeFail,
			Failures: []runtests.CheckFailure{
				{
					Name:           firstTopLevel.Name(),
					Result:         runtests.FailureModeFail,
					FailureMessage: firstTopLevel.FailureReason(),
					OutputFiles:    []string{debugPathForCheck(firstTopLevel)},
				},
			},
		}
		if diff := cmp.Diff(wantFailureMode, gotFailureMode); diff != "" {
			t.Errorf("RunChecks() returned unexpected failureMode (-want +got):\n%s", diff)
		}
		if _, err := os.Stat(filepath.Join(outputsDir, debugPathForCheck(noTopLevel))); !os.IsNotExist(err) {
			t.Errorf("expected no debug file for %s, got stat err: %v", noTopLevel.Name(), err)
		}
		if _, err := os.Stat(filepath.Join(outputsDir, debugPathForCheck(firstTopLevel))); err != nil {
			t.Errorf("expected debug file for %s, got stat err: %v", firstTopLevel.Name(), err)
		}

		wantErrors := []*runtests.FailureReasonError{
			{Message: "pre-existing error 1"},
			{Message: noTopLevel.FailureReason()},
			{Message: firstTopLevel.FailureReason()},
			{Message: secondTopLevel.FailureReason()},
		}
		if diff := cmp.Diff(wantErrors, summary.Tests[0].FailureReason.Errors); diff != "" {
			t.Errorf("failing_test_1 FailureReason.Errors diff (-want +got):\n%s", diff)
		}
	})

	t.Run("flake_without_top_level_test", func(t *testing.T) {
		outputsDir := t.TempDir()
		summary := newSummary()
		flakeNoTopLevel := mockCheck{
			name:             "flake_no_top_level",
			failureReason:    "flaky context",
			skipTopLevelTest: true,
			isFlake:          true,
		}

		got, gotFailureMode, err := RunChecks([]FailureModeCheck{flakeNoTopLevel}, &TestingOutputs{TestSummary: &summary}, outputsDir)
		if err != nil {
			t.Fatalf("RunChecks() failed: %v", err)
		}
		if len(got) != 0 {
			t.Errorf("RunChecks() returned %d top-level tests, want 0", len(got))
		}
		wantFailureMode := &runtests.FailureModeSummary{
			Result:   runtests.FailureModePass,
			Failures: []runtests.CheckFailure{},
		}
		if diff := cmp.Diff(wantFailureMode, gotFailureMode); diff != "" {
			t.Errorf("RunChecks() returned unexpected failureMode (-want +got):\n%s", diff)
		}
		if gotErrors := summary.Tests[0].FailureReason.Errors; len(gotErrors) != 2 || gotErrors[1].Message != flakeNoTopLevel.FailureReason() {
			t.Errorf("failing_test_1 FailureReason.Errors = %+v, want enriched with %q", gotErrors, flakeNoTopLevel.FailureReason())
		}
	})

	t.Run("synthetic_test_case_without_top_level_test", func(t *testing.T) {
		outputsDir := t.TempDir()
		summary := newSummary()
		synthNoTopLevel := mockCheck{
			name:                  "synth_no_top_level",
			testName:              "failing_test_1",
			failureReason:         "synthetic case context",
			emitSyntheticTestCase: true,
			skipTopLevelTest:      true,
		}
		topLevelCheck := mockCheck{
			name:          "top_level_check",
			failureReason: "top-level reason",
		}

		got, _, err := RunChecks([]FailureModeCheck{synthNoTopLevel, topLevelCheck}, &TestingOutputs{TestSummary: &summary}, outputsDir)
		if err != nil {
			t.Fatalf("RunChecks() failed: %v", err)
		}
		if len(got) != 1 || got[0].Name != checkTestNamePrefix+topLevelCheck.Name() {
			t.Errorf("RunChecks() returned top-level tests %+v, want only %q", got, checkTestNamePrefix+topLevelCheck.Name())
		}
		if gotCases := len(summary.Tests[0].Cases); gotCases != 3 {
			t.Errorf("len(failing_test_1.Cases) = %d, want 3 (2 existing + 1 synthetic)", gotCases)
		}
	})
}
