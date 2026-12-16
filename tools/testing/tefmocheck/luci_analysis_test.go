// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package tefmocheck

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
	"github.com/google/go-cmp/cmp/cmpopts"
	analysispb "go.chromium.org/luci/analysis/proto/v1"
	"google.golang.org/protobuf/encoding/protojson"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/testing/resultdb"
	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
)

func boolPtr(v bool) *bool { return &v }

func baseTestExonerationConfig(dryRun bool, runRPC func(context.Context, string, []byte) ([]byte, error)) *ExonerationConfig {
	return &ExonerationConfig{
		DryRun:             dryRun,
		MaxExoneratedTests: 5,
		Project:            "fuchsia",
		LUCIAnalysisHost:   "analysis.api.luci.app",
		Variant: map[string]string{
			"builder":          "core.x64-debug",
			"board":            "boards/x64.gni",
			"product":          "products/core.gni",
			"build_type":       "debug",
			"test_environment": "QEMU-x64",
		},
		GitilesCommit: &analysispb.GitilesCommit{
			Host:       "fuchsia.googlesource.com",
			Project:    "fuchsia",
			Ref:        "refs/heads/main",
			CommitHash: "deadbeef",
			Position:   123456,
		},
		Changelists: []*analysispb.GerritChange{
			{
				Host:     "fuchsia-review.googlesource.com",
				Project:  "fuchsia",
				Change:   1922567,
				Patchset: 1,
			},
		},
		RunRdbRPC: runRPC,
	}
}

func TestApplyStabilityExoneration(t *testing.T) {
	suiteDetail := runtests.TestDetails{
		Name: "fuchsia-pkg://fuchsia.com/pkg#meta/suite.cm",
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{SuiteName: "SuiteA", CaseName: "Case1", Format: "GoogleTest"},
			},
		},
	}
	structuredCase1ID := structuredCaseTestID(resultdb.DetermineSubInvocationTarget(&suiteDetail), resultdb.DetermineScheme(&suiteDetail), &suiteDetail, &suiteDetail.Cases[0])

	tests := []struct {
		name               string
		dryRun             bool
		maxExoneratedTests int
		swarmingTaskName   string
		inputTests         []runtests.TestDetails
		respVariants       []*analysispb.TestVariantStabilityAnalysis
		wantRPCCalled      bool
		wantQueriedIDs     []string
		wantTests          []runtests.TestDetails
	}{
		{
			name:   "active mode exonerates suite when all failing cases match structured ID",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/suite.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						SetupSucceeded:    boolPtr(true),
						TeardownSucceeded: boolPtr(true),
						Cases: []runtests.TestCaseResult{
							{SuiteName: "SuiteA", CaseName: "Case1", Format: "GoogleTest", Status: runtests.TestFailure},
							{SuiteName: "SuiteA", CaseName: "Case2", Format: "GoogleTest", Status: runtests.TestSuccess},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId:    structuredCase1ID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true},
				},
			},
			wantRPCCalled: true,
			wantQueriedIDs: []string{
				structuredCase1ID,
				"fuchsia-pkg://fuchsia.com/pkg#meta/suite.cm/SuiteA:Case1",
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/suite.cm",
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: suiteExonerationExplanation,
						SetupSucceeded:         boolPtr(true),
						TeardownSucceeded:      boolPtr(true),
						Cases: []runtests.TestCaseResult{
							{
								SuiteName:              "SuiteA",
								CaseName:               "Case1",
								Format:                 "GoogleTest",
								Status:                 runtests.TestExonerated,
								ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
								Tags: []build.TestTag{
									{Key: exonerationFlakeRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "structured"},
								},
							},
							{SuiteName: "SuiteA", CaseName: "Case2", Format: "GoogleTest", Status: runtests.TestSuccess},
						},
					},
				},
			},
		},
		{
			name:   "active mode keeps suite FAIL when only one of two failing cases is unstable",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/partial.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "SuiteB", CaseName: "FlakyCase", Format: "GoogleTest", Status: runtests.TestFailure},
							{SuiteName: "SuiteB", CaseName: "RealRegression", Format: "GoogleTest", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId:      "fuchsia-pkg://fuchsia.com/pkg#meta/partial.cm/SuiteB:FlakyCase",
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true},
					FlakeRate:   &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true},
				},
				{
					TestId:      "fuchsia-pkg://fuchsia.com/pkg#meta/partial.cm/SuiteB:RealRegression",
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: false},
					FlakeRate:   &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: false},
				},
			},
			wantRPCCalled: true,
			wantTests: []runtests.TestDetails{
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/partial.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								SuiteName:              "SuiteB",
								CaseName:               "FlakyCase",
								Format:                 "GoogleTest",
								Status:                 runtests.TestExonerated,
								ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met failure_rate and flake_rate criteria).",
								Tags: []build.TestTag{
									{Key: exonerationFailureRateTagKey, Value: "true"},
									{Key: exonerationFlakeRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "legacy"},
								},
							},
							{SuiteName: "SuiteB", CaseName: "RealRegression", Format: "GoogleTest", Status: runtests.TestFailure},
						},
					},
				},
			},
		},
		{
			name:   "active mode keeps suite FAIL when an unstable failing case precluded other cases",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/precluded.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "SuiteC", CaseName: "FlakyCrash", Format: "GoogleTest", Status: runtests.TestFailure},
							{SuiteName: "SuiteC", CaseName: "NeverRan", Format: "GoogleTest", Status: runtests.TestPrecluded},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId:    "fuchsia-pkg://fuchsia.com/pkg#meta/precluded.cm/SuiteC:FlakyCrash",
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true},
				},
				// Defensive: the precluded case is never queried, because
				// IsFailure(TestPrecluded) is false. Marking it unstable checks
				// that it still isn't exonerated if a verdict comes back.
				{
					TestId:    "fuchsia-pkg://fuchsia.com/pkg#meta/precluded.cm/SuiteC:NeverRan",
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true},
				},
			},
			wantRPCCalled: true,
			wantTests: []runtests.TestDetails{
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/precluded.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								SuiteName:              "SuiteC",
								CaseName:               "FlakyCrash",
								Format:                 "GoogleTest",
								Status:                 runtests.TestExonerated,
								ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
								Tags: []build.TestTag{
									{Key: exonerationFlakeRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "legacy"},
								},
							},
							{SuiteName: "SuiteC", CaseName: "NeverRan", Format: "GoogleTest", Status: runtests.TestPrecluded},
						},
					},
				},
			},
		},
		{
			name:   "dry-run mode preserves FAIL status and tags both exonerated (true) and non-exonerated (false) tests",
			dryRun: true,
			inputTests: []runtests.TestDetails{
				{
					Name:   "host_x64/caseless_unstable",
					Status: runtests.TestFailure,
				},
				{
					Name:   "host_x64/caseless_stable",
					Status: runtests.TestFailure,
				},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/suite.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "SuiteA", CaseName: "Case1", Format: "GoogleTest", Status: runtests.TestFailure},
						},
					},
				},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/partial.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "SuiteB", CaseName: "FlakyCase", Format: "GoogleTest", Status: runtests.TestFailure},
							{SuiteName: "SuiteB", CaseName: "StableCase", Format: "GoogleTest", Status: runtests.TestFailure},
							{SuiteName: "SuiteB", CaseName: "PassingCase", Format: "GoogleTest", Status: runtests.TestSuccess},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId:      "host_x64/caseless_unstable",
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true},
				},
				{
					TestId:      "host_x64/caseless_stable",
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: false},
					FlakeRate:   &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: false},
				},
				{
					TestId:    structuredCase1ID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true},
				},
				{
					TestId:      "fuchsia-pkg://fuchsia.com/pkg#meta/partial.cm/SuiteB:FlakyCase",
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true},
				},
				{
					TestId:      "fuchsia-pkg://fuchsia.com/pkg#meta/partial.cm/SuiteB:StableCase",
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: false},
				},
			},
			wantRPCCalled: true,
			wantTests: []runtests.TestDetails{
				{
					Name:   "host_x64/caseless_unstable",
					Status: runtests.TestFailure,
					Tags: []build.TestTag{
						{Key: exonerationDryRunTagKey, Value: "true"},
						{Key: exonerationFailureRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
				{
					Name:   "host_x64/caseless_stable",
					Status: runtests.TestFailure,
					Tags: []build.TestTag{
						{Key: exonerationDryRunTagKey, Value: "false"},
					},
				},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/suite.cm",
					Status: runtests.TestFailure,
					Tags: []build.TestTag{
						{Key: exonerationDryRunTagKey, Value: "true"},
					},
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								SuiteName: "SuiteA",
								CaseName:  "Case1",
								Format:    "GoogleTest",
								Status:    runtests.TestFailure,
								Tags: []build.TestTag{
									{Key: exonerationDryRunTagKey, Value: "true"},
									{Key: exonerationFlakeRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "structured"},
								},
							},
						},
					},
				},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/partial.cm",
					Status: runtests.TestFailure,
					Tags: []build.TestTag{
						{Key: exonerationDryRunTagKey, Value: "false"},
					},
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								SuiteName: "SuiteB",
								CaseName:  "FlakyCase",
								Format:    "GoogleTest",
								Status:    runtests.TestFailure,
								Tags: []build.TestTag{
									{Key: exonerationDryRunTagKey, Value: "true"},
									{Key: exonerationFailureRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "legacy"},
								},
							},
							{
								SuiteName: "SuiteB",
								CaseName:  "StableCase",
								Format:    "GoogleTest",
								Status:    runtests.TestFailure,
								Tags: []build.TestTag{
									{Key: exonerationDryRunTagKey, Value: "false"},
								},
							},
							{SuiteName: "SuiteB", CaseName: "PassingCase", Format: "GoogleTest", Status: runtests.TestSuccess},
						},
					},
				},
			},
		},
		{
			name:               "active mode skips RPC and exoneration when failed targets exceed MaxExoneratedTests",
			dryRun:             false,
			maxExoneratedTests: 1,
			inputTests: []runtests.TestDetails{
				{Name: "host_x64/flake_1", Status: runtests.TestFailure},
				{Name: "host_x64/flake_2", Status: runtests.TestFailure},
			},
			wantRPCCalled: false,
			wantTests: []runtests.TestDetails{
				{Name: "host_x64/flake_1", Status: runtests.TestFailure},
				{Name: "host_x64/flake_2", Status: runtests.TestFailure},
			},
		},
		{
			name:               "active mode exonerates unstable targets within MaxExoneratedTests even when another failure is stable",
			dryRun:             false,
			maxExoneratedTests: 2,
			inputTests: []runtests.TestDetails{
				{Name: "host_x64/flake_1", Status: runtests.TestFailure},
				{Name: "host_x64/real_regression", Status: runtests.TestFailure},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{TestId: "host_x64/flake_1", FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true}},
				{TestId: "host_x64/real_regression", FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: false}},
			},
			wantRPCCalled: true,
			wantTests: []runtests.TestDetails{
				{
					Name:   "host_x64/flake_1",
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFlakeRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
				{Name: "host_x64/real_regression", Status: runtests.TestFailure},
			},
		},
		{
			name:               "dry-run mode still tags all evaluated failures when matched targets exceed MaxExoneratedTests",
			dryRun:             true,
			maxExoneratedTests: 1,
			inputTests: []runtests.TestDetails{
				{Name: "host_x64/flake_1", Status: runtests.TestFailure},
				{Name: "host_x64/flake_2", Status: runtests.TestFailure},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{TestId: "host_x64/flake_1", FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true}},
				{TestId: "host_x64/flake_2", FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true}},
			},
			wantRPCCalled: true,
			wantTests: []runtests.TestDetails{
				{
					Name:   "host_x64/flake_1",
					Status: runtests.TestFailure,
					Tags: []build.TestTag{
						{Key: exonerationDryRunTagKey, Value: "true"},
						{Key: exonerationFlakeRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
				{
					Name:   "host_x64/flake_2",
					Status: runtests.TestFailure,
					Tags: []build.TestTag{
						{Key: exonerationDryRunTagKey, Value: "true"},
						{Key: exonerationFlakeRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
			},
		},
		{
			name:   "multiplied test with passes followed by failure is never exonerated or queried",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/multiplied.cm",
					Status: runtests.TestSuccess,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "SuiteM", CaseName: "CaseM", Status: runtests.TestSuccess},
						},
					},
				},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/multiplied.cm",
					Status: runtests.TestSuccess,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								SuiteName: "SuiteM",
								CaseName:  "CaseM",
								Status:    runtests.TestSuccess,
							},
						},
					},
				},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/multiplied.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "SuiteM", CaseName: "CaseM", Status: runtests.TestFailure},
						},
					},
				},
			},
			wantRPCCalled: false,
			wantTests: []runtests.TestDetails{
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/multiplied.cm",
					Status: runtests.TestSuccess,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "SuiteM", CaseName: "CaseM", Status: runtests.TestSuccess},
						},
					},
				},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/multiplied.cm",
					Status: runtests.TestSuccess,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								SuiteName: "SuiteM",
								CaseName:  "CaseM",
								Status:    runtests.TestSuccess,
							},
						},
					},
				},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/multiplied.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "SuiteM", CaseName: "CaseM", Status: runtests.TestFailure},
						},
					},
				},
			},
		},
		{
			name:   "in-task flake (FAIL followed by PASS) and INFRA_FAIL are skipped without RPC",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{Name: "host_x64/in_task_flake", Status: runtests.TestFailure},
				{Name: "host_x64/in_task_flake", Status: runtests.TestSuccess},
				{Name: "host_x64/infra_broken", Status: runtests.TestInfraFailure},
			},
			wantRPCCalled: false,
			wantTests: []runtests.TestDetails{
				{Name: "host_x64/in_task_flake", Status: runtests.TestFailure},
				{Name: "host_x64/in_task_flake", Status: runtests.TestSuccess},
				{Name: "host_x64/infra_broken", Status: runtests.TestInfraFailure},
			},
		},
		{
			name:   "failed setup or teardown skips RPC and leaves suite and caseless tests FAIL",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/teardown_fail.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						TeardownSucceeded: boolPtr(false),
						Cases: []runtests.TestCaseResult{
							{SuiteName: "S", CaseName: "C", Status: runtests.TestFailure},
						},
					},
				},
				{
					Name:   "host_x64/caseless_setup_fail",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						SetupSucceeded: boolPtr(false),
					},
				},
			},
			wantRPCCalled: false,
			wantTests: []runtests.TestDetails{
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/teardown_fail.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						TeardownSucceeded: boolPtr(false),
						Cases: []runtests.TestCaseResult{
							{SuiteName: "S", CaseName: "C", Status: runtests.TestFailure},
						},
					},
				},
				{
					Name:   "host_x64/caseless_setup_fail",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						SetupSucceeded: boolPtr(false),
					},
				},
			},
		},
		{
			name:   "multi-attempt target is excluded when any attempt has INFRA_FAIL or failed setup/teardown",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{Name: "host_x64/fail_then_infra", Status: runtests.TestFailure},
				{Name: "host_x64/fail_then_infra", Status: runtests.TestInfraFailure},
				{Name: "host_x64/infra_then_fail", Status: runtests.TestInfraFailure},
				{Name: "host_x64/infra_then_fail", Status: runtests.TestFailure},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/retry_teardown_fail.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						TeardownSucceeded: boolPtr(true),
						Cases: []runtests.TestCaseResult{
							{SuiteName: "S", CaseName: "C", Status: runtests.TestFailure},
						},
					},
				},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/retry_teardown_fail.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						TeardownSucceeded: boolPtr(false),
						Cases: []runtests.TestCaseResult{
							{SuiteName: "S", CaseName: "C", Status: runtests.TestFailure},
						},
					},
				},
			},
			wantRPCCalled: false,
			wantTests: []runtests.TestDetails{
				{Name: "host_x64/fail_then_infra", Status: runtests.TestFailure},
				{Name: "host_x64/fail_then_infra", Status: runtests.TestInfraFailure},
				{Name: "host_x64/infra_then_fail", Status: runtests.TestInfraFailure},
				{Name: "host_x64/infra_then_fail", Status: runtests.TestFailure},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/retry_teardown_fail.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						TeardownSucceeded: boolPtr(true),
						Cases: []runtests.TestCaseResult{
							{SuiteName: "S", CaseName: "C", Status: runtests.TestFailure},
						},
					},
				},
				{
					Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/retry_teardown_fail.cm",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						TeardownSucceeded: boolPtr(false),
						Cases: []runtests.TestCaseResult{
							{SuiteName: "S", CaseName: "C", Status: runtests.TestFailure},
						},
					},
				},
			},
		},
		{
			name:   "SKIP, EXONERATED, and IsTestingFailureMode entries do not exclude failing attempts",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{Name: "testing_failure_mode/synthetic_check", IsTestingFailureMode: true, Status: runtests.TestSuccess},
				{Name: "testing_failure_mode/synthetic_fail", IsTestingFailureMode: true, Status: runtests.TestFailure},
				{Name: "host_x64/skip_then_fail", Status: runtests.TestSkipped},
				{Name: "host_x64/skip_then_fail", Status: runtests.TestFailure},
				{Name: "host_x64/exonerated_then_fail", Status: runtests.TestExonerated},
				{Name: "host_x64/exonerated_then_fail", Status: runtests.TestFailure},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{TestId: "host_x64/skip_then_fail", FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true}},
				{TestId: "host_x64/exonerated_then_fail", FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true}},
			},
			wantRPCCalled: true,
			wantTests: []runtests.TestDetails{
				{Name: "testing_failure_mode/synthetic_check", IsTestingFailureMode: true, Status: runtests.TestSuccess},
				{Name: "testing_failure_mode/synthetic_fail", IsTestingFailureMode: true, Status: runtests.TestFailure},
				{Name: "host_x64/skip_then_fail", Status: runtests.TestSkipped},
				{
					Name:   "host_x64/skip_then_fail",
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFlakeRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
				{Name: "host_x64/exonerated_then_fail", Status: runtests.TestExonerated},
				{
					Name:   "host_x64/exonerated_then_fail",
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met failure_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFailureRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
			},
		},
		{
			name:             "multiplied shard skips exoneration",
			dryRun:           false,
			swarmingTaskName: "multiplied:fuchsia-0001 | core.x64-debug",
			inputTests: []runtests.TestDetails{
				{Name: "host_x64/unstable", Status: runtests.TestFailure},
			},
			wantRPCCalled: false,
			wantTests: []runtests.TestDetails{
				{Name: "host_x64/unstable", Status: runtests.TestFailure},
			},
		},
		{
			name:   "target tagged is_multiplied_run is excluded",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{
					Name:   "host_x64/multiplied_test",
					Status: runtests.TestFailure,
					Tags:   []build.TestTag{{Key: runtests.MultipliedRunTagKey, Value: "true"}},
				},
			},
			wantRPCCalled: false,
			wantTests: []runtests.TestDetails{
				{
					Name:   "host_x64/multiplied_test",
					Status: runtests.TestFailure,
					Tags:   []build.TestTag{{Key: runtests.MultipliedRunTagKey, Value: "true"}},
				},
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			rpcCalled := false
			var gotQueriedIDs []string
			runRPC := func(_ context.Context, _ string, reqBytes []byte) ([]byte, error) {
				rpcCalled = true
				var req analysispb.QueryTestVariantStabilityRequest
				if err := protojson.Unmarshal(reqBytes, &req); err != nil {
					t.Fatalf("protojson.Unmarshal request: %v", err)
				}
				for _, tv := range req.GetTestVariants() {
					gotQueriedIDs = append(gotQueriedIDs, tv.GetTestId())
				}
				return protojson.Marshal(&analysispb.QueryTestVariantStabilityResponse{
					TestVariants: tc.respVariants,
				})
			}

			summary := &runtests.TestSummary{Tests: tc.inputTests}
			outputs := &TestingOutputs{TestSummary: summary}
			if tc.swarmingTaskName != "" {
				outputs.SwarmingSummary = &SwarmingTaskSummary{
					Results: &SwarmingRpcsTaskResult{Name: tc.swarmingTaskName},
				}
			}
			cfg := baseTestExonerationConfig(tc.dryRun, runRPC)
			if tc.maxExoneratedTests > 0 {
				cfg.MaxExoneratedTests = tc.maxExoneratedTests
			}
			if err := ApplyStabilityExoneration(context.Background(), cfg, outputs); err != nil {
				t.Fatalf("ApplyStabilityExoneration returned unexpected error: %v", err)
			}
			if rpcCalled != tc.wantRPCCalled {
				t.Fatalf("rpcCalled = %v, want %v", rpcCalled, tc.wantRPCCalled)
			}
			if tc.wantQueriedIDs != nil {
				sortStrings := cmpopts.SortSlices(func(a, b string) bool { return a < b })
				if diff := cmp.Diff(tc.wantQueriedIDs, gotQueriedIDs, sortStrings); diff != "" {
					t.Errorf("queried test IDs mismatch (-want +got):\n%s", diff)
				}
			}
			if diff := cmp.Diff(tc.wantTests, summary.Tests); diff != "" {
				t.Errorf("summary.Tests mismatch (-want +got):\n%s", diff)
			}
		})
	}
}

func TestLoadExonerationConfigAndDefaultRdbRPC(t *testing.T) {
	cfgDir := t.TempDir()
	cfgPath := filepath.Join(cfgDir, "exoneration.json")
	cfgJSON := `{
		"dry_run": true,
		"max_exonerated_tests": 5,
		"project": "turquoise",
		"luci_analysis_host": "127.0.0.1:8080",
		"variant": {"builder": "sorrel-debug"},
		"gitiles_commit": {
			"host": "turquoise-internal.googlesource.com",
			"project": "integration",
			"ref": "refs/heads/main",
			"commit_hash": "abc123",
			"position": 42
		},
		"changelists": [
			{
				"host": "turquoise-internal-review.googlesource.com",
				"project": "vendor/google",
				"change": 999,
				"patchset": 3
			}
		]
	}`
	if err := os.WriteFile(cfgPath, []byte(cfgJSON), 0o600); err != nil {
		t.Fatalf("WriteFile: %v", err)
	}

	loaded, err := LoadExonerationConfig(cfgPath)
	if err != nil {
		t.Fatalf("LoadExonerationConfig: %v", err)
	}
	if !loaded.DryRun || loaded.MaxExoneratedTests != 5 || loaded.Project != "turquoise" || loaded.GitilesCommit.GetPosition() != 42 || len(loaded.Changelists) != 1 {
		t.Fatalf("unexpected loaded config: %+v", loaded)
	}

	// Negative max_exonerated_tests or missing luci_analysis_host should be rejected on load.
	negPath := filepath.Join(cfgDir, "neg.json")
	if err := os.WriteFile(negPath, []byte(`{"project":"fuchsia","luci_analysis_host":"analysis.api.luci.app","max_exonerated_tests":-1}`), 0o600); err != nil {
		t.Fatalf("WriteFile neg: %v", err)
	}
	if _, err := LoadExonerationConfig(negPath); err == nil {
		t.Errorf("expected error for negative max_exonerated_tests, got nil")
	}
	noHostPath := filepath.Join(cfgDir, "no_host.json")
	if err := os.WriteFile(noHostPath, []byte(`{"project":"fuchsia"}`), 0o600); err != nil {
		t.Fatalf("WriteFile no_host: %v", err)
	}
	if _, err := LoadExonerationConfig(noHostPath); err == nil {
		t.Errorf("expected error for missing luci_analysis_host, got nil")
	}

	noProjectPath := filepath.Join(cfgDir, "no_project.json")
	if err := os.WriteFile(noProjectPath, []byte(`{"luci_analysis_host":"analysis.api.luci.app"}`), 0o600); err != nil {
		t.Fatalf("WriteFile no_project: %v", err)
	}
	if _, err := LoadExonerationConfig(noProjectPath); err == nil {
		t.Errorf("expected error for missing project, got nil")
	}

	// Exercise defaultRunRdbRPC via a fake rdb script on PATH.
	binDir := t.TempDir()
	argsFile := filepath.Join(binDir, "rdb_args.txt")
	fakeRdb := filepath.Join(binDir, "rdb")
	script := fmt.Sprintf("#!/bin/sh\nprintf '%%s\\n' \"$@\" > %q\ncat >/dev/null\nprintf '{\"testVariants\":[{\"testId\":\"failing_test\",\"failureRate\":{\"isMet\":true}}]}'\n", argsFile)
	if err := os.WriteFile(fakeRdb, []byte(script), 0o755); err != nil {
		t.Fatalf("WriteFile fake rdb: %v", err)
	}
	t.Setenv("PATH", binDir+string(os.PathListSeparator)+os.Getenv("PATH"))

	summary := &runtests.TestSummary{
		Tests: []runtests.TestDetails{
			{Name: "failing_test", Status: runtests.TestFailure},
		},
	}
	loaded.DryRun = false
	if err := ApplyStabilityExoneration(context.Background(), loaded, &TestingOutputs{TestSummary: summary}); err != nil {
		t.Fatalf("ApplyStabilityExoneration with fake rdb: %v", err)
	}
	if got := summary.Tests[0].Status; got != runtests.TestExonerated {
		t.Errorf("failing_test Status = %v, want EXONERATED", got)
	}
	if got := summary.Tests[0].ExonerationExplanation; got == "" {
		t.Errorf("failing_test ExonerationExplanation is empty, want non-empty")
	}
	gotArgsBytes, err := os.ReadFile(argsFile)
	if err != nil {
		t.Fatalf("ReadFile args: %v", err)
	}
	wantArgs := []string{"rpc", "-host", "127.0.0.1:8080", "luci.analysis.v1.TestVariants", "QueryStability"}
	if diff := cmp.Diff(wantArgs, strings.Split(strings.TrimSpace(string(gotArgsBytes)), "\n")); diff != "" {
		t.Errorf("rdb args mismatch (-want +got):\n%s", diff)
	}

	// Verify fail-open when rdb exits non-zero.
	failScript := "#!/bin/sh\necho 'rpc unavailable' >&2\nexit 1\n"
	if err := os.WriteFile(fakeRdb, []byte(failScript), 0o755); err != nil {
		t.Fatalf("WriteFile failing rdb: %v", err)
	}
	failSummary := &runtests.TestSummary{
		Tests: []runtests.TestDetails{
			{Name: "still_failing", Status: runtests.TestFailure},
		},
	}
	if err := ApplyStabilityExoneration(context.Background(), loaded, &TestingOutputs{TestSummary: failSummary}); err == nil {
		t.Errorf("expected error when rdb exits non-zero, got nil")
	}
	if got := failSummary.Tests[0].Status; got != runtests.TestFailure {
		t.Errorf("still_failing Status = %v after RPC failure, want FAIL", got)
	}

	// Verify batching when more than maxStabilityBatchSize (100) test IDs are queried.
	var batchCases []runtests.TestCaseResult
	for i := range 60 {
		batchCases = append(batchCases, runtests.TestCaseResult{
			SuiteName:   "BatchSuite",
			CaseName:    fmt.Sprintf("Case%02d", i),
			DisplayName: fmt.Sprintf("BatchSuite.Case%02d", i),
			Status:      runtests.TestFailure,
		})
	}
	batchSummary := &runtests.TestSummary{
		Tests: []runtests.TestDetails{
			{
				Name:       "fuchsia-pkg://fuchsia.com/batch#meta/batch.cm",
				Status:     runtests.TestFailure,
				TestResult: runtests.TestResult{Cases: batchCases},
			},
		},
	}
	var batchSizes []int
	batchCfg := baseTestExonerationConfig(false, func(_ context.Context, _ string, reqBytes []byte) ([]byte, error) {
		var req analysispb.QueryTestVariantStabilityRequest
		if err := protojson.Unmarshal(reqBytes, &req); err != nil {
			t.Fatalf("unmarshaling batch request: %v", err)
		}
		batchSizes = append(batchSizes, len(req.GetTestVariants()))
		var resp analysispb.QueryTestVariantStabilityResponse
		for _, tv := range req.GetTestVariants() {
			resp.TestVariants = append(resp.TestVariants, &analysispb.TestVariantStabilityAnalysis{
				TestId:    tv.GetTestId(),
				FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true},
			})
		}
		return protojson.Marshal(&resp)
	})
	if err := ApplyStabilityExoneration(context.Background(), batchCfg, &TestingOutputs{TestSummary: batchSummary}); err != nil {
		t.Fatalf("ApplyStabilityExoneration batching failed: %v", err)
	}
	if diff := cmp.Diff([]int{100, 20}, batchSizes); diff != "" {
		t.Errorf("batchSizes diff (-want +got):\n%s", diff)
	}
	if got := batchSummary.Tests[0].Status; got != runtests.TestExonerated {
		t.Errorf("batched suite status = %q, want %q", got, runtests.TestExonerated)
	}

	// Verify fail-open error (no panic) if ApplyStabilityExoneration is called directly with an empty host.
	emptyHostCfg := &ExonerationConfig{Project: "fuchsia"}
	if err := ApplyStabilityExoneration(context.Background(), emptyHostCfg, &TestingOutputs{TestSummary: failSummary}); err == nil {
		t.Errorf("expected error when LUCIAnalysisHost is empty, got nil")
	}
	if got := failSummary.Tests[0].Status; got != runtests.TestFailure {
		t.Errorf("still_failing Status = %v after empty-host error, want FAIL", got)
	}
}

func TestStructuredAndLegacyTestIDs(t *testing.T) {
	if got, want := resultdb.LegacyTestCaseID("pkg.cm", "Suite", "Case"), "pkg.cm/Suite:Case"; got != want {
		t.Errorf("LegacyTestCaseID = %q, want %q", got, want)
	}

	runnerSuite := &runtests.TestDetails{
		Name:   "fuchsia-pkg://fuchsia.com/pkg#meta/suite.cm",
		Runner: "test_runner",
	}
	runnerCase := &runtests.TestCaseResult{
		SuiteName:   "SuiteA",
		CaseName:    "Case1",
		DisplayName: "SuiteA.Case1",
	}
	if got, want := resultdb.LegacyTestCaseIDForCase(runnerSuite, runnerCase), "fuchsia-pkg://fuchsia.com/pkg#meta/suite.cm/:SuiteA.Case1"; got != want {
		t.Errorf("LegacyTestCaseIDForCase(runner) = %q, want %q", got, want)
	}
	noRunnerSuite := &runtests.TestDetails{Name: "fuchsia-pkg://fuchsia.com/pkg#meta/suite.cm"}
	if got, want := resultdb.LegacyTestCaseIDForCase(noRunnerSuite, runnerCase), "fuchsia-pkg://fuchsia.com/pkg#meta/suite.cm/SuiteA:Case1"; got != want {
		t.Errorf("LegacyTestCaseIDForCase(no runner) = %q, want %q", got, want)
	}

	detailCases := []struct {
		name string
		test *runtests.TestDetails
		want string
	}{
		{
			name: "caseless host binary",
			test: &runtests.TestDetails{Name: "host_x64/my_test"},
			want: `:host_x64/flat!flat::#host_x64/my_test`,
		},
		{
			name: "caseless GN label",
			test: &runtests.TestDetails{Name: "//build/api:script_commands_test"},
			want: `:build/flat!flat::#//build/api\:script_commands_test`,
		},
		{
			name: "caseless fuchsia-pkg",
			test: &runtests.TestDetails{Name: "fuchsia-pkg://fuchsia.com/pkg#meta/my_test.cm"},
			want: `:fuchsia-pkg/flat!flat::#fuchsia-pkg\://fuchsia.com/pkg\#meta/my_test.cm`,
		},
		{
			name: "caseless fuchsia-pkg with product bundle suffix",
			test: &runtests.TestDetails{Name: "fuchsia-pkg://fuchsia.com/pkg#meta/my_test.cm-core.x64"},
			want: `:fuchsia-pkg/flat/core.x64!flat::#fuchsia-pkg\://fuchsia.com/pkg\#meta/my_test.cm`,
		},
		{
			name: "caseless leading reserved character",
			test: &runtests.TestDetails{Name: "!leading_bang"},
			want: `:flat!flat::#[\!leading_bang]`,
		},
		{
			name: "caseless over 512 byte name returns empty",
			test: &runtests.TestDetails{Name: strings.Repeat("x", 513)},
			want: ``,
		},
	}
	for _, tc := range detailCases {
		t.Run(tc.name, func(t *testing.T) {
			if got := structuredDetailTestID(tc.test); got != tc.want {
				t.Errorf("structuredDetailTestID(%q) = %q, want %q", tc.test.Name, got, tc.want)
			}
		})
	}

	caseTests := []struct {
		name string
		test *runtests.TestDetails
		want string
	}{
		{
			name: "cased fuchsia-pkg gtest bundled under fuchsia",
			test: &runtests.TestDetails{
				Name: "fuchsia-pkg://fuchsia.com/pkg#meta/my_test.cm",
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{SuiteName: "SuiteA", CaseName: "!Reserved:Name", Format: "GoogleTest"},
					},
				},
			},
			want: `:fuchsia-pkg/GoogleTest!fuchsia:fuchsia-pkg\://fuchsia.com/pkg\#meta/my_test.cm:SuiteA#[\!Reserved\:Name]`,
		},
		{
			name: "cased fuchsia-pkg gtest empty suite falls back to undefined",
			test: &runtests.TestDetails{
				Name: "fuchsia-pkg://fuchsia.com/pkg#meta/my_test.cm-core.x64",
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{SuiteName: "", CaseName: "CaseOnly", Format: "GoogleTest"},
					},
				},
			},
			want: `:fuchsia-pkg/GoogleTest/core.x64!fuchsia:fuchsia-pkg\://fuchsia.com/pkg\#meta/my_test.cm:undefined#CaseOnly`,
		},
		{
			name: "cased fuchsia-pkg ftf uses undefined fine name and preserves FTF token",
			test: &runtests.TestDetails{
				Name: "fuchsia-pkg://fuchsia.com/flatland#meta/flatland.cm",
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{CaseName: "main", Format: "FTF"},
					},
				},
			},
			want: `:fuchsia-pkg/FTF!fuchsia:fuchsia-pkg\://fuchsia.com/flatland\#meta/flatland.cm:undefined#main`,
		},
		{
			name: "cased fuchsia-pkg rust crate root",
			test: &runtests.TestDetails{
				Name: "fuchsia-pkg://fuchsia.com/rust_pkg#meta/rust_test.cm",
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{CaseName: "tests::it_works", Format: "Rust"},
					},
				},
			},
			want: `:fuchsia-pkg/Rust!fuchsia:fuchsia-pkg\://fuchsia.com/rust_pkg\#meta/rust_test.cm:crate#tests\:\:it_works`,
		},
		{
			name: "cased fuchsia-pkg go uses directory and DisplayName",
			test: &runtests.TestDetails{
				Name:    "fuchsia-pkg://fuchsia.com/go_pkg#meta/go_test.cm",
				GNLabel: "//src/foo:foo_test($host_toolchain)",
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{CaseName: "TestBar", DisplayName: "TestBar/sub:1", Format: "Go"},
					},
				},
			},
			want: `:fuchsia-pkg/Go!fuchsia:fuchsia-pkg\://fuchsia.com/go_pkg\#meta/go_test.cm:src/foo#TestBar/sub\:1`,
		},
		{
			name: "cased host mobly bundled uniformly under fuchsia",
			test: &runtests.TestDetails{
				Name: "host_x64/mobly_test",
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{SuiteName: "MySuite", CaseName: "test_foo", Format: "Mobly"},
					},
				},
			},
			want: `:host_x64/Mobly!fuchsia:host_x64/mobly_test:MySuite#test_foo`,
		},
		{
			name: "cased host gtest bundled uniformly under fuchsia",
			test: &runtests.TestDetails{
				Name: "host_x64/gtest_bin",
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{SuiteName: "SuiteA", CaseName: "Case1", Format: "GoogleTest"},
					},
				},
			},
			want: `:host_x64/GoogleTest!fuchsia:host_x64/gtest_bin:SuiteA#Case1`,
		},
		{
			name: "cased leading reserved character sanitizes coarseName",
			test: &runtests.TestDetails{
				Name: "!leading/gtest_bin",
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{SuiteName: "SuiteA", CaseName: "Case1", Format: "GoogleTest"},
					},
				},
			},
			want: `:\!leading/GoogleTest!fuchsia:[\!leading/gtest_bin]:SuiteA#Case1`,
		},
	}
	for _, tc := range caseTests {
		t.Run(tc.name, func(t *testing.T) {
			scheme := resultdb.DetermineScheme(tc.test)
			target := resultdb.DetermineSubInvocationTarget(tc.test)
			if got := structuredCaseTestID(target, scheme, tc.test, &tc.test.Cases[0]); got != tc.want {
				t.Errorf("structuredCaseTestID = %q, want %q", got, tc.want)
			}
		})
	}

	oversizedCoarse := &runtests.TestDetails{
		Name: "fuchsia-pkg://fuchsia.com/" + strings.Repeat("p", 290),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{{SuiteName: "S", CaseName: "C", Format: "GoogleTest"}},
		},
	}
	if got := structuredCaseTestID(resultdb.DetermineSubInvocationTarget(oversizedCoarse), resultdb.DetermineScheme(oversizedCoarse), oversizedCoarse, &oversizedCoarse.Cases[0]); got != "" {
		t.Errorf("structuredCaseTestID(oversized coarse) = %q, want empty", got)
	}
}

func recentVerdicts(pos int64, count int) []*analysispb.TestVariantStabilityAnalysis_FailureRate_RecentVerdict {
	verdicts := make([]*analysispb.TestVariantStabilityAnalysis_FailureRate_RecentVerdict, count)
	for i := range count {
		verdicts[i] = &analysispb.TestVariantStabilityAnalysis_FailureRate_RecentVerdict{Position: pos}
	}
	return verdicts
}

func TestDualIDFreshnessTransition(t *testing.T) {
	caselessDetail := &runtests.TestDetails{Name: "fuchsia-pkg://fuchsia.com/pkg#meta/caseless.cm"}
	caselessNewID := structuredDetailTestID(caselessDetail)
	caselessLegacyID := caselessDetail.Name

	moblyDetail := &runtests.TestDetails{
		Name: "host_x64/mobly_suite",
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{SuiteName: "MoblySuite", CaseName: "test_case", Format: "Mobly"},
			},
		},
	}
	moblyNewID := structuredCaseTestID(resultdb.DetermineSubInvocationTarget(moblyDetail), resultdb.DetermineScheme(moblyDetail), moblyDetail, &moblyDetail.Cases[0])
	moblyLegacyID := resultdb.LegacyTestCaseIDForCase(moblyDetail, &moblyDetail.Cases[0])

	gtestSuite := &runtests.TestDetails{
		Name: "fuchsia-pkg://fuchsia.com/gtest_pkg#meta/suite.cm",
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{SuiteName: "SuiteA", CaseName: "Case1", Format: "GoogleTest"},
				{SuiteName: "SuiteA", CaseName: "Case2", Format: "GoogleTest"},
			},
		},
	}
	gtestScheme := resultdb.DetermineScheme(gtestSuite)
	gtestTarget := resultdb.DetermineSubInvocationTarget(gtestSuite)
	case1NewID := structuredCaseTestID(gtestTarget, gtestScheme, gtestSuite, &gtestSuite.Cases[0])
	case1LegacyID := resultdb.LegacyTestCaseIDForCase(gtestSuite, &gtestSuite.Cases[0])
	case2NewID := structuredCaseTestID(gtestTarget, gtestScheme, gtestSuite, &gtestSuite.Cases[1])
	case2LegacyID := resultdb.LegacyTestCaseIDForCase(gtestSuite, &gtestSuite.Cases[1])

	longPkgName := "fuchsia-pkg://fuchsia.com/" + strings.Repeat("p", 450)
	oversizedStructSuite := &runtests.TestDetails{
		Name: longPkgName,
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{SuiteName: "S", CaseName: "C", Format: "GoogleTest"},
			},
		},
	}
	oversizedLegacyID := resultdb.LegacyTestCaseIDForCase(oversizedStructSuite, &oversizedStructSuite.Cases[0])

	tests := []struct {
		name           string
		dryRun         bool
		criteria       *analysispb.TestStabilityCriteria
		inputTests     []runtests.TestDetails
		respVariants   []*analysispb.TestVariantStabilityAnalysis
		wantQueriedIDs []string
		wantTests      []runtests.TestDetails
	}{
		{
			name:       "pre-migration active legacy ID exonerates when new ID has no history",
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{TestId: caselessNewID},
				{
					TestId: caselessLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          true,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						EndPosition:   293000,
						TotalVerdicts: 500,
					},
				},
			},
			wantQueriedIDs: []string{
				caselessNewID,
				caselessLegacyID,
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessLegacyID,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met failure_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFailureRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
			},
		},
		{
			name:       "pre-migration 1-CL try dry run on new ID at newer position does not drop active legacy exoneration",
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: caselessNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293050, 1),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293050,
						TotalVerdicts: 1,
					},
				},
				{
					TestId: caselessLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          true,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 500,
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessLegacyID,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met failure_rate and flake_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFailureRateTagKey, Value: "true"},
						{Key: exonerationFlakeRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
			},
		},
		{
			name:   "pre-migration live legacy ID overrides frozen historical structured ID",
			dryRun: true,
			inputTests: []runtests.TestDetails{
				{
					Name:   moblyDetail.Name,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "test_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: moblyNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          true,
						RecentVerdicts: recentVerdicts(292500, 6),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   292500,
						TotalVerdicts: 12,
					},
				},
				{
					TestId: moblyLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293000,
						TotalVerdicts: 150,
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   moblyDetail.Name,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								SuiteName: "MoblySuite",
								CaseName:  "test_case",
								Format:    "Mobly",
								Status:    runtests.TestFailure,
								Tags:      []build.TestTag{{Key: exonerationDryRunTagKey, Value: "false"}},
							},
						},
					},
					Tags: []build.TestTag{{Key: exonerationDryRunTagKey, Value: "false"}},
				},
			},
		},
		{
			name:       "post-migration new outage on new ID exonerates immediately before 5 verdicts",
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: caselessNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          true,
						RecentVerdicts: recentVerdicts(293100, 3),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						EndPosition:   293100,
						TotalVerdicts: 3,
					},
				},
				{
					TestId: caselessLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessLegacyID,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met failure_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFailureRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "structured"},
					},
				},
			},
		},
		{
			name:       "post-migration early warmup below 5 verdicts preserves legacy FailureRate",
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: caselessNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293100, 4),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						EndPosition:   293100,
						TotalVerdicts: 4,
					},
				},
				{
					TestId: caselessLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          true,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessLegacyID,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met failure_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFailureRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
			},
		},
		{
			name:       "post-migration 5 clean verdicts on new ID drops frozen legacy FailureRate",
			dryRun:     true,
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: caselessNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293100, 5),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293100,
						TotalVerdicts: 5,
					},
				},
				{
					TestId: caselessLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          true,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessLegacyID,
					Status: runtests.TestFailure,
					Tags:   []build.TestTag{{Key: exonerationDryRunTagKey, Value: "false"}},
				},
			},
		},
		{
			name:       "post-migration FailureRate and FlakeRate resolve independently during flake warmup",
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: caselessNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293100, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293100,
						TotalVerdicts: 20,
					},
				},
				{
					TestId: caselessLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          true,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 500,
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessLegacyID,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFlakeRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
			},
		},
		{
			name:       "post-migration new FailureRate merges with legacy FlakeRate during warmup",
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: caselessNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          true,
						RecentVerdicts: recentVerdicts(293100, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293100,
						TotalVerdicts: 20,
					},
				},
				{
					TestId: caselessLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 500,
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessLegacyID,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met failure_rate and flake_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFailureRateTagKey, Value: "true"},
						{Key: exonerationFlakeRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "mixed"},
					},
				},
			},
		},
		{
			name: "post-migration full flake window honoring response criteria drops frozen legacy FlakeRate",
			criteria: &analysispb.TestStabilityCriteria{
				FlakeRate: &analysispb.TestStabilityCriteria_FlakeRateCriteria{MinWindow: 80},
			},
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: caselessNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293200, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293200,
						TotalVerdicts: 80,
					},
				},
				{
					TestId: caselessLegacyID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 500,
					},
				},
			},
			wantTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
		},
		{
			name:       "low-traffic builder keeps legacy FlakeRate until new ID reaches minWindow",
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: caselessNewID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293100,
						TotalVerdicts: 25,
					},
				},
				{
					TestId: caselessLegacyID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 25,
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessLegacyID,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFlakeRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
			},
		},
		{
			name:       "equal position tie preserves active flake example exoneration",
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: caselessNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						TotalVerdicts: 200,
					},
				},
				{
					TestId: caselessLegacyID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet: true,
						FlakeExamples: []*analysispb.TestVariantStabilityAnalysis_FlakeRate_VerdictExample{
							{Position: 293000},
						},
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessLegacyID,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFlakeRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "true"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
			},
		},
		{
			name: "cased suite resolves per-case freshness independently",
			inputTests: []runtests.TestDetails{
				{
					Name:   gtestSuite.Name,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "SuiteA", CaseName: "Case1", Format: "GoogleTest", Status: runtests.TestFailure},
							{SuiteName: "SuiteA", CaseName: "Case2", Format: "GoogleTest", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: case1NewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293100, 6),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						EndPosition:   293100,
						TotalVerdicts: 6,
					},
				},
				{
					TestId: case1LegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          true,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
				},
				{
					TestId: case2NewID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293100,
						TotalVerdicts: 10,
					},
				},
				{
					TestId: case2LegacyID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 300,
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   gtestSuite.Name,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "SuiteA", CaseName: "Case1", Format: "GoogleTest", Status: runtests.TestFailure},
							{
								SuiteName:              "SuiteA",
								CaseName:               "Case2",
								Format:                 "GoogleTest",
								Status:                 runtests.TestExonerated,
								ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
								Tags: []build.TestTag{
									{Key: exonerationFlakeRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "legacy"},
								},
							},
						},
					},
				},
			},
		},
		{
			name: "oversized structured ID is skipped by validation and falls back cleanly to legacy ID",
			inputTests: []runtests.TestDetails{
				{
					Name:   oversizedStructSuite.Name,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "S", CaseName: "C", Format: "GoogleTest", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId:      oversizedLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true},
				},
			},
			wantQueriedIDs: []string{oversizedLegacyID},
			wantTests: []runtests.TestDetails{
				{
					Name:   oversizedStructSuite.Name,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: suiteExonerationExplanation,
						Cases: []runtests.TestCaseResult{
							{
								SuiteName:              "S",
								CaseName:               "C",
								Format:                 "GoogleTest",
								Status:                 runtests.TestExonerated,
								ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met failure_rate criteria).",
								Tags: []build.TestTag{
									{Key: exonerationFailureRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "legacy"},
								},
							},
						},
					},
				},
			},
		},
		{
			name:   "residual Dec 1 structured verdicts plus 1 fresh dry run do not drop active legacy FailureRate",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{
					Name:   moblyDetail.Name,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "test_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: moblyNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: append(recentVerdicts(293070, 1), recentVerdicts(292580, 5)...),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						EndPosition:   293070,
						TotalVerdicts: 6,
					},
				},
				{
					TestId: moblyLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          true,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						EndPosition:   293000,
						TotalVerdicts: 50,
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   moblyDetail.Name,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: suiteExonerationExplanation,
						Cases: []runtests.TestCaseResult{
							{
								SuiteName:              "MoblySuite",
								CaseName:               "test_case",
								Format:                 "Mobly",
								Status:                 runtests.TestExonerated,
								ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met failure_rate criteria).",
								Tags: []build.TestTag{
									{Key: exonerationFailureRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "legacy"},
								},
							},
						},
					},
				},
			},
		},
		{
			name:   "residual Dec 1 high-volume structured verdicts plus 1 fresh dry run do not drop active legacy FlakeRate",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{
					Name:   moblyDetail.Name,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "test_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: moblyNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: append(recentVerdicts(293070, 1), recentVerdicts(292580, 9)...),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293070,
						TotalVerdicts: 100,
					},
				},
				{
					TestId: moblyLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 500,
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   moblyDetail.Name,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: suiteExonerationExplanation,
						Cases: []runtests.TestCaseResult{
							{
								SuiteName:              "MoblySuite",
								CaseName:               "test_case",
								Format:                 "Mobly",
								Status:                 runtests.TestExonerated,
								ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
								Tags: []build.TestTag{
									{Key: exonerationFlakeRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "legacy"},
								},
							},
						},
					},
				},
			},
		},
		{
			name:   "residual Dec 1 history plus 5 fresh clean verdicts cuts over both FailureRate and FlakeRate once TotalVerdicts reaches minWindow",
			dryRun: false,
			inputTests: []runtests.TestDetails{
				{
					Name:   moblyDetail.Name,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "test_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: moblyNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: append(recentVerdicts(293070, 5), recentVerdicts(292580, 5)...),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293070,
						TotalVerdicts: 105,
					},
				},
				{
					TestId: moblyLegacyID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          true,
						RecentVerdicts: recentVerdicts(293000, 10),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 500,
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   moblyDetail.Name,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "test_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
		},
		{
			name:       "post-migration new FlakeRate outage exonerates immediately before reaching minWindow",
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: caselessNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: recentVerdicts(293100, 3),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293100,
						TotalVerdicts: 3,
					},
				},
				{
					TestId: caselessLegacyID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293000,
						TotalVerdicts: 500,
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessLegacyID,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFlakeRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "structured"},
					},
				},
			},
		},
		{
			name:       "4 fresh verdicts with high TotalVerdicts do not drop active legacy FlakeRate",
			inputTests: []runtests.TestDetails{{Name: caselessLegacyID, Status: runtests.TestFailure}},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: caselessNewID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet:          false,
						RecentVerdicts: append(recentVerdicts(293100, 4), recentVerdicts(292580, 6)...),
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293100,
						TotalVerdicts: 120,
					},
				},
				{
					TestId: caselessLegacyID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 500,
					},
				},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessLegacyID,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
					},
					Tags: []build.TestTag{
						{Key: exonerationFlakeRateTagKey, Value: "true"},
						{Key: exonerationCIEvidenceTagKey, Value: "false"},
						{Key: exonerationIDSourceTagKey, Value: "legacy"},
					},
				},
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			var gotQueriedIDs []string
			cfg := baseTestExonerationConfig(tc.dryRun, func(_ context.Context, _ string, reqBytes []byte) ([]byte, error) {
				var req analysispb.QueryTestVariantStabilityRequest
				if err := protojson.Unmarshal(reqBytes, &req); err != nil {
					t.Fatalf("protojson.Unmarshal request: %v", err)
				}
				for _, tv := range req.GetTestVariants() {
					gotQueriedIDs = append(gotQueriedIDs, tv.GetTestId())
				}
				return protojson.Marshal(&analysispb.QueryTestVariantStabilityResponse{
					Criteria:     tc.criteria,
					TestVariants: tc.respVariants,
				})
			})
			summary := &runtests.TestSummary{Tests: tc.inputTests}
			if err := ApplyStabilityExoneration(context.Background(), cfg, &TestingOutputs{TestSummary: summary}); err != nil {
				t.Fatalf("ApplyStabilityExoneration failed: %v", err)
			}
			if tc.wantQueriedIDs != nil {
				sortStrings := cmpopts.SortSlices(func(a, b string) bool { return a < b })
				if diff := cmp.Diff(tc.wantQueriedIDs, gotQueriedIDs, sortStrings); diff != "" {
					t.Errorf("queried IDs mismatch (-want +got):\n%s", diff)
				}
			}
			if diff := cmp.Diff(tc.wantTests, summary.Tests); diff != "" {
				t.Errorf("summary.Tests mismatch (-want +got):\n%s", diff)
			}
		})
	}

	// Verify defensive nil/same-ID/legacy-only edge cases of selectStabilityAnalysis directly.
	if got := selectStabilityAnalysis(nil, "a", "b"); got != nil {
		t.Errorf("selectStabilityAnalysis(nil) = %v, want nil", got)
	}
	if got := selectStabilityAnalysis(&stabilityResult{analyses: map[string]*analysispb.TestVariantStabilityAnalysis{"other": {TestId: "other"}}}, "a", "b"); got != nil {
		t.Errorf("selectStabilityAnalysis(both missing) = %v, want nil", got)
	}
	sameIDRes := &stabilityResult{
		analyses: map[string]*analysispb.TestVariantStabilityAnalysis{
			"same": {
				TestId:      "same",
				FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true},
			},
		},
	}
	if got := selectStabilityAnalysis(sameIDRes, "same", "same"); got == nil || !got.GetFailureRate().GetIsMet() {
		t.Errorf("selectStabilityAnalysis(sameID) = %v, want FailureRate.IsMet=true", got)
	}
	legacyOnlyZeroPos := &stabilityResult{
		analyses: map[string]*analysispb.TestVariantStabilityAnalysis{
			"legacy_only": {
				TestId:    "legacy_only",
				FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true},
			},
		},
	}
	if got := selectStabilityAnalysis(legacyOnlyZeroPos, "missing_struct", "legacy_only"); got == nil || !got.GetFlakeRate().GetIsMet() {
		t.Errorf("selectStabilityAnalysis(legacy_only) = %v, want FlakeRate.IsMet=true", got)
	}
	// Equal-position ties preserve an active FailureRate decision on either ID.
	equalPosPreservesActive := &stabilityResult{
		analyses: map[string]*analysispb.TestVariantStabilityAnalysis{
			"struct": {
				TestId: "struct",
				FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
					IsMet:          true,
					RecentVerdicts: recentVerdicts(500, 1),
				},
			},
			"legacy": {
				TestId: "legacy",
				FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
					IsMet:          false,
					RecentVerdicts: recentVerdicts(500, 6),
				},
			},
		},
	}
	if got := selectStabilityAnalysis(equalPosPreservesActive, "struct", "legacy"); got == nil || !got.GetFailureRate().GetIsMet() {
		t.Errorf("selectStabilityAnalysis(equalPosPreservesActive) = %v, want FailureRate.IsMet=true preserved on equal position tie", got)
	}

	// Verify orderByFreshness handles nil inputs, ordering, ties, and olderPos directly.
	structAt200 := &analysispb.TestVariantStabilityAnalysis{
		TestId:    "struct",
		FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{EndPosition: 200},
	}
	legacyAt100 := &analysispb.TestVariantStabilityAnalysis{
		TestId:    "legacy",
		FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{EndPosition: 100},
	}
	legacyAt300 := &analysispb.TestVariantStabilityAnalysis{
		TestId:    "legacy",
		FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{EndPosition: 300},
	}
	legacyAt200 := &analysispb.TestVariantStabilityAnalysis{
		TestId:    "legacy",
		FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{EndPosition: 200},
	}
	legacyAt0 := &analysispb.TestVariantStabilityAnalysis{
		TestId: "legacy_zero_pos",
	}
	orderCases := []struct {
		name         string
		structuredTV *analysispb.TestVariantStabilityAnalysis
		legacyTV     *analysispb.TestVariantStabilityAnalysis
		wantNewer    *analysispb.TestVariantStabilityAnalysis
		wantOlder    *analysispb.TestVariantStabilityAnalysis
		wantOlderPos int64
	}{
		{
			name:         "nil structured falls back to zero-position legacy",
			structuredTV: nil,
			legacyTV:     legacyAt0,
			wantNewer:    legacyAt0,
			wantOlder:    nil,
			wantOlderPos: 0,
		},
		{
			name:         "nil structured falls back to legacy",
			structuredTV: nil,
			legacyTV:     legacyAt100,
			wantNewer:    legacyAt100,
			wantOlder:    nil,
			wantOlderPos: 0,
		},
		{
			name:         "nil legacy falls back to structured",
			structuredTV: structAt200,
			legacyTV:     nil,
			wantNewer:    structAt200,
			wantOlder:    nil,
			wantOlderPos: 0,
		},
		{
			name:         "fresher legacy wins",
			structuredTV: structAt200,
			legacyTV:     legacyAt300,
			wantNewer:    legacyAt300,
			wantOlder:    structAt200,
			wantOlderPos: 200,
		},
		{
			name:         "fresher structured wins",
			structuredTV: structAt200,
			legacyTV:     legacyAt100,
			wantNewer:    structAt200,
			wantOlder:    legacyAt100,
			wantOlderPos: 100,
		},
		{
			name:         "tie prefers structured",
			structuredTV: structAt200,
			legacyTV:     legacyAt200,
			wantNewer:    structAt200,
			wantOlder:    legacyAt200,
			wantOlderPos: 200,
		},
	}
	for _, oc := range orderCases {
		t.Run("orderByFreshness/"+oc.name, func(t *testing.T) {
			newer, older, olderPos := orderByFreshness(oc.structuredTV, oc.legacyTV)
			if newer != oc.wantNewer || older != oc.wantOlder || olderPos != oc.wantOlderPos {
				t.Errorf("orderByFreshness = (%v, %v, %d), want (%v, %v, %d)", newer, older, olderPos, oc.wantNewer, oc.wantOlder, oc.wantOlderPos)
			}
		})
	}
}

func TestMultiRunSameTargetMasking(t *testing.T) {
	targetName := "host_x64/multi_run_mobly"
	moblySample := &runtests.TestDetails{
		Name: targetName,
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{SuiteName: "MoblySuite", CaseName: "flaky_case", Format: "Mobly"},
				{SuiteName: "MoblySuite", CaseName: "other_flaky_case", Format: "Mobly"},
			},
		},
	}
	scheme := resultdb.DetermineScheme(moblySample)
	subTarget := resultdb.DetermineSubInvocationTarget(moblySample)
	flakyID := structuredCaseTestID(subTarget, scheme, moblySample, &moblySample.Cases[0])
	otherFlakyID := structuredCaseTestID(subTarget, scheme, moblySample, &moblySample.Cases[1])

	caselessTarget := "fuchsia-pkg://fuchsia.com/multi#meta/caseless.cm"
	caselessID := structuredDetailTestID(&runtests.TestDetails{Name: caselessTarget})

	tests := []struct {
		name         string
		dryRun       bool
		inputTests   []runtests.TestDetails
		respVariants []*analysispb.TestVariantStabilityAnalysis
		wantTests    []runtests.TestDetails
	}{
		{
			name: "blocks exoneration when earlier run has unexonerated case",
			inputTests: []runtests.TestDetails{
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "real_bug", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "flaky_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{TestId: flakyID, FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true}},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "real_bug", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "flaky_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
		},
		{
			name: "blocks earlier exonerated run when later run is unexonerated caseless failure",
			inputTests: []runtests.TestDetails{
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "flaky_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
				{
					Name:   targetName,
					Status: runtests.TestFailure,
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{TestId: flakyID, FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true}},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "flaky_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
				{
					Name:   targetName,
					Status: runtests.TestFailure,
				},
			},
		},
		{
			name: "exonerates all failing runs when every run qualifies",
			inputTests: []runtests.TestDetails{
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "flaky_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "other_flaky_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{TestId: flakyID, FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true}},
				{TestId: otherFlakyID, FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{IsMet: true}},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   targetName,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: suiteExonerationExplanation,
						Cases: []runtests.TestCaseResult{
							{
								SuiteName:              "MoblySuite",
								CaseName:               "flaky_case",
								Format:                 "Mobly",
								Status:                 runtests.TestExonerated,
								ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met failure_rate criteria).",
								Tags: []build.TestTag{
									{Key: exonerationFailureRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "structured"},
								},
							},
						},
					},
				},
				{
					Name:   targetName,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: suiteExonerationExplanation,
						Cases: []runtests.TestCaseResult{
							{
								SuiteName:              "MoblySuite",
								CaseName:               "other_flaky_case",
								Format:                 "Mobly",
								Status:                 runtests.TestExonerated,
								ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met flake_rate criteria).",
								Tags: []build.TestTag{
									{Key: exonerationFlakeRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "structured"},
								},
							},
						},
					},
				},
			},
		},
		{
			name:   "dry-run blocks suite and case tags when sibling run is unexonerated",
			dryRun: true,
			inputTests: []runtests.TestDetails{
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "flaky_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "real_bug", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{TestId: flakyID, FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true}},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								SuiteName: "MoblySuite",
								CaseName:  "flaky_case",
								Format:    "Mobly",
								Status:    runtests.TestFailure,
								Tags:      []build.TestTag{{Key: exonerationDryRunTagKey, Value: "false"}},
							},
						},
					},
					Tags: []build.TestTag{{Key: exonerationDryRunTagKey, Value: "false"}},
				},
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								SuiteName: "MoblySuite",
								CaseName:  "real_bug",
								Format:    "Mobly",
								Status:    runtests.TestFailure,
								Tags:      []build.TestTag{{Key: exonerationDryRunTagKey, Value: "false"}},
							},
						},
					},
					Tags: []build.TestTag{{Key: exonerationDryRunTagKey, Value: "false"}},
				},
			},
		},
		{
			name:   "dry-run blocks caseless detail when paired with unexonerated sibling",
			dryRun: true,
			inputTests: []runtests.TestDetails{
				{Name: caselessTarget, Status: runtests.TestFailure},
				{
					Name:   caselessTarget,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "S", CaseName: "real_bug", Format: "GoogleTest", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{TestId: caselessID, FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true}},
			},
			wantTests: []runtests.TestDetails{
				{
					Name:   caselessTarget,
					Status: runtests.TestFailure,
					Tags:   []build.TestTag{{Key: exonerationDryRunTagKey, Value: "false"}},
				},
				{
					Name:   caselessTarget,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{
								SuiteName: "S",
								CaseName:  "real_bug",
								Format:    "GoogleTest",
								Status:    runtests.TestFailure,
								Tags:      []build.TestTag{{Key: exonerationDryRunTagKey, Value: "false"}},
							},
						},
					},
					Tags: []build.TestTag{{Key: exonerationDryRunTagKey, Value: "false"}},
				},
			},
		},
		{
			name: "passing sibling run excludes target via shouldExcludeTarget",
			inputTests: []runtests.TestDetails{
				{Name: targetName, Status: runtests.TestSuccess},
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "flaky_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{TestId: flakyID, FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true}},
			},
			wantTests: []runtests.TestDetails{
				{Name: targetName, Status: runtests.TestSuccess},
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "flaky_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
		},
		{
			name: "skipped sibling run does not block single failing run",
			inputTests: []runtests.TestDetails{
				{Name: targetName, Status: runtests.TestSkipped},
				{
					Name:   targetName,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						Cases: []runtests.TestCaseResult{
							{SuiteName: "MoblySuite", CaseName: "flaky_case", Format: "Mobly", Status: runtests.TestFailure},
						},
					},
				},
			},
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{TestId: flakyID, FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{IsMet: true}},
			},
			wantTests: []runtests.TestDetails{
				{Name: targetName, Status: runtests.TestSkipped},
				{
					Name:   targetName,
					Status: runtests.TestExonerated,
					TestResult: runtests.TestResult{
						ExonerationExplanation: suiteExonerationExplanation,
						Cases: []runtests.TestCaseResult{
							{
								SuiteName:              "MoblySuite",
								CaseName:               "flaky_case",
								Format:                 "Mobly",
								Status:                 runtests.TestExonerated,
								ExonerationExplanation: "Exonerated by LUCI Analysis stability check (met failure_rate criteria).",
								Tags: []build.TestTag{
									{Key: exonerationFailureRateTagKey, Value: "true"},
									{Key: exonerationCIEvidenceTagKey, Value: "false"},
									{Key: exonerationIDSourceTagKey, Value: "structured"},
								},
							},
						},
					},
				},
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			cfg := baseTestExonerationConfig(tc.dryRun, func(_ context.Context, _ string, _ []byte) ([]byte, error) {
				return protojson.Marshal(&analysispb.QueryTestVariantStabilityResponse{
					TestVariants: tc.respVariants,
				})
			})
			summary := &runtests.TestSummary{Tests: tc.inputTests}
			if err := ApplyStabilityExoneration(context.Background(), cfg, &TestingOutputs{TestSummary: summary}); err != nil {
				t.Fatalf("ApplyStabilityExoneration failed: %v", err)
			}
			if diff := cmp.Diff(tc.wantTests, summary.Tests); diff != "" {
				t.Errorf("summary.Tests mismatch (-want +got):\n%s", diff)
			}
		})
	}
}

func TestExonerationTelemetryTags(t *testing.T) {
	detail := &runtests.TestDetails{Name: "fuchsia-pkg://fuchsia.com/telemetry_pkg#meta/test.cm"}
	structID := structuredDetailTestID(detail)
	legacyID := detail.Name
	cl := &analysispb.Changelist{Host: "fuchsia-review.googlesource.com", Change: 12345, Patchset: 1}

	tests := []struct {
		name         string
		dryRun       bool
		respVariants []*analysispb.TestVariantStabilityAnalysis
		wantStatus   runtests.TestStatus
		wantTags     []build.TestTag
	}{
		{
			name: "CI unexpected failure verdict sets ci_evidence true",
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: structID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet: true,
						RecentVerdicts: []*analysispb.TestVariantStabilityAnalysis_FailureRate_RecentVerdict{
							{Position: 293000, UnexpectedRuns: 1, TotalRuns: 1},
						},
					},
				},
			},
			wantStatus: runtests.TestExonerated,
			wantTags: []build.TestTag{
				{Key: exonerationFailureRateTagKey, Value: "true"},
				{Key: exonerationCIEvidenceTagKey, Value: "true"},
				{Key: exonerationIDSourceTagKey, Value: "structured"},
			},
		},
		{
			name: "CI passing verdict with CL unexpected verdict sets ci_evidence false",
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: structID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet: true,
						RecentVerdicts: []*analysispb.TestVariantStabilityAnalysis_FailureRate_RecentVerdict{
							{Position: 293000, UnexpectedRuns: 0, TotalRuns: 1},
							{Position: 293001, UnexpectedRuns: 1, TotalRuns: 1, Changelists: []*analysispb.Changelist{cl}},
						},
					},
				},
			},
			wantStatus: runtests.TestExonerated,
			wantTags: []build.TestTag{
				{Key: exonerationFailureRateTagKey, Value: "true"},
				{Key: exonerationCIEvidenceTagKey, Value: "false"},
				{Key: exonerationIDSourceTagKey, Value: "structured"},
			},
		},
		{
			name: "CL-only flake examples set ci_evidence false",
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: legacyID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 100,
						FlakeExamples: []*analysispb.TestVariantStabilityAnalysis_FlakeRate_VerdictExample{
							{Position: 293000, Changelists: []*analysispb.Changelist{cl}},
						},
					},
				},
			},
			wantStatus: runtests.TestExonerated,
			wantTags: []build.TestTag{
				{Key: exonerationFlakeRateTagKey, Value: "true"},
				{Key: exonerationCIEvidenceTagKey, Value: "false"},
				{Key: exonerationIDSourceTagKey, Value: "legacy"},
			},
		},
		{
			name: "CI flake example plus CL failure sets ci_evidence true and mixed source",
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: structID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet: true,
						RecentVerdicts: []*analysispb.TestVariantStabilityAnalysis_FailureRate_RecentVerdict{
							{Position: 293100, UnexpectedRuns: 1, TotalRuns: 1, Changelists: []*analysispb.Changelist{cl}},
						},
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         false,
						EndPosition:   293100,
						TotalVerdicts: 3,
					},
				},
				{
					TestId: legacyID,
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 500,
						FlakeExamples: []*analysispb.TestVariantStabilityAnalysis_FlakeRate_VerdictExample{
							{Position: 293000},
						},
					},
				},
			},
			wantStatus: runtests.TestExonerated,
			wantTags: []build.TestTag{
				{Key: exonerationFailureRateTagKey, Value: "true"},
				{Key: exonerationFlakeRateTagKey, Value: "true"},
				{Key: exonerationCIEvidenceTagKey, Value: "true"},
				{Key: exonerationIDSourceTagKey, Value: "mixed"},
			},
		},
		{
			name: "CI failure in unmet FailureRate sets ci_evidence true when FlakeRate is met",
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: structID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet: false,
						RecentVerdicts: []*analysispb.TestVariantStabilityAnalysis_FailureRate_RecentVerdict{
							{Position: 293000, UnexpectedRuns: 1, TotalRuns: 1},
						},
					},
					FlakeRate: &analysispb.TestVariantStabilityAnalysis_FlakeRate{
						IsMet:         true,
						EndPosition:   293000,
						TotalVerdicts: 100,
						FlakeExamples: []*analysispb.TestVariantStabilityAnalysis_FlakeRate_VerdictExample{
							{Position: 293000, Changelists: []*analysispb.Changelist{cl}},
						},
					},
				},
			},
			wantStatus: runtests.TestExonerated,
			wantTags: []build.TestTag{
				{Key: exonerationFlakeRateTagKey, Value: "true"},
				{Key: exonerationCIEvidenceTagKey, Value: "true"},
				{Key: exonerationIDSourceTagKey, Value: "structured"},
			},
		},
		{
			name:   "dry-run records ci_evidence and id_source alongside dry_run true",
			dryRun: true,
			respVariants: []*analysispb.TestVariantStabilityAnalysis{
				{
					TestId: structID,
					FailureRate: &analysispb.TestVariantStabilityAnalysis_FailureRate{
						IsMet: true,
						RecentVerdicts: []*analysispb.TestVariantStabilityAnalysis_FailureRate_RecentVerdict{
							{Position: 293000, UnexpectedRuns: 1, TotalRuns: 1},
						},
					},
				},
			},
			wantStatus: runtests.TestFailure,
			wantTags: []build.TestTag{
				{Key: exonerationDryRunTagKey, Value: "true"},
				{Key: exonerationFailureRateTagKey, Value: "true"},
				{Key: exonerationCIEvidenceTagKey, Value: "true"},
				{Key: exonerationIDSourceTagKey, Value: "structured"},
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			cfg := baseTestExonerationConfig(tc.dryRun, func(_ context.Context, _ string, _ []byte) ([]byte, error) {
				return protojson.Marshal(&analysispb.QueryTestVariantStabilityResponse{
					TestVariants: tc.respVariants,
				})
			})
			summary := &runtests.TestSummary{
				Tests: []runtests.TestDetails{{Name: detail.Name, Status: runtests.TestFailure}},
			}
			if err := ApplyStabilityExoneration(context.Background(), cfg, &TestingOutputs{TestSummary: summary}); err != nil {
				t.Fatalf("ApplyStabilityExoneration failed: %v", err)
			}
			if len(summary.Tests) != 1 {
				t.Fatalf("len(summary.Tests) = %d, want 1", len(summary.Tests))
			}
			got := summary.Tests[0]
			if got.Status != tc.wantStatus {
				t.Errorf("Status = %v, want %v", got.Status, tc.wantStatus)
			}
			if diff := cmp.Diff(tc.wantTags, got.Tags); diff != "" {
				t.Errorf("Tags mismatch (-want +got):\n%s", diff)
			}
		})
	}
}
