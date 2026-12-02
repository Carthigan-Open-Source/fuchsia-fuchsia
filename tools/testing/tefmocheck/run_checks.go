// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package tefmocheck

import (
	"fmt"
	"log"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
)

const checkTestNamePrefix = "testing_failure_mode/"

func debugPathForCheck(check FailureModeCheck) string {
	return filepath.Join(checkTestNamePrefix, check.Name(), "debug.txt")
}

// DefaultChecks returns the built-in Go failure mode checks in evaluation order
// (from most specific to least specific).
func DefaultChecks() []FailureModeCheck {
	checks := []FailureModeCheck{
		&CdcEthernetStateCheck{
			RequiredTags: map[string]string{
				"device_type": "Sorrel",
				"product":     "vendor/google/products/fuchsia_internal.gni",
			},
		},
	}
	checks = append(checks, NearbyStringsChecks()...)
	checks = append(checks, FailureReasonChecks()...)
	checks = append(checks, MassTestFailureCheck{MaxFailed: 5})
	// TaskStateChecks should go toward the end, since they're not very specific.
	checks = append(checks, TaskStateChecks...)
	// No tests being run is only an issue if the task didn't fail for another
	// reason, since conditions handled by many other checks can result in a
	// missing summary.json. So run this check last.
	checks = append(checks, NoTestsRanCheck{})
	return checks
}

func categoryRank(cat runtests.FailureCategory) int {
	switch cat {
	case runtests.CategoryInfra:
		return 3
	case runtests.CategoryInfraOrSystem:
		return 2
	case runtests.CategorySystemOrTest:
		return 1
	default:
		return 0
	}
}

// appendFailureReason adds the `Errors` from `extra` to `primary` and returns
// the result. If `primary` is `nil`, we return `nil` so the errors from `extra`
// don't effectively *become* the primary failure reason for failures that
// don't already have one.
func appendFailureReason(primary *runtests.FailureReason, extra *runtests.FailureReason) *runtests.FailureReason {
	if primary == nil {
		return nil
	}
	if extra == nil {
		return primary
	}
	primary.Errors = append(primary.Errors, extra.Errors...)
	return primary
}

// RunChecks runs the given checks on the given TestingOutputs and returns both
// legacy synthetic TestDetails entries and a structured FailureModeSummary
// (with Result=FailureModePass when no non-exoneration check with
// EmitTopLevelTest() matched).
// A failed test means the Check() returned true. All matching checks are
// incorporated into FailureReason.Errors on matching failing tests and test
// cases, but checks with EmitTopLevelTest() == false do not emit top-level
// tests or FailureModeSummary.Failures entries (and do not prevent subsequent
// checks from doing so). After the first non-flake failed check with
// EmitTopLevelTest() == true, no further synthetic test cases, top-level tests,
// or FailureModeSummary.Failures entries will be emitted. Entries will not be
// returned for skipped, passed, or exoneration checks.
// Rationale: In order for the bugs associated with top-level check tests to be
// useful, we want a failure to be associated only with the most specific,
// helpful failure modes, which then get routed to specific bugs. Hence only a
// single non-flake top-level failure test is returned. However, adding
// additional entries to FailureReason.Errors on existing failing tests does not
// cause additional bugs to be filed, so we include all matching checks there
// for extra context.
// Rationale for not returning passed tests:
// We want to be able to add many checks without cluttering the output test summary
// with noise. Our flake detection system will identify a test that appears as a failure on
// one run of a swarming task, and then disappears on other runs of that same task as a flake.
func RunChecks(checks []FailureModeCheck, to *TestingOutputs, outputsDir string) ([]runtests.TestDetails, *runtests.FailureModeSummary, error) {
	var checkTests []runtests.TestDetails
	var checkFailures []runtests.CheckFailure
	var fatalCheck FailureModeCheck
	var highestFlakeCategory runtests.FailureCategory
	var primaryFlakeCheck FailureModeCheck
	reachedFailure := false
	for _, check := range checks {
		if failed := check.Check(to); !failed {
			continue
		}

		if check.IsExoneration() {
			if to == nil || to.TestSummary == nil {
				log.Printf("Warning: exoneration check %s matched but TestingOutputs or TestSummary is nil; ignoring", check.Name())
				continue
			}
			attributedTestName := check.TestName()
			if attributedTestName == "" {
				log.Printf("Warning: exoneration check %s matched but is not attributed to a specific test; ignoring", check.Name())
				continue
			}
			foundMatch := false
			for i := range to.TestSummary.Tests {
				test := &to.TestSummary.Tests[i]
				if !runtests.IsFailure(test.Status) {
					continue
				}
				if test.Name != attributedTestName {
					continue
				}
				foundMatch = true
				test.Status = runtests.TestExonerated
				for j := range test.Cases {
					if runtests.IsFailure(test.Cases[j].Status) {
						test.Cases[j].Status = runtests.TestExonerated
					}
				}
			}
			if !foundMatch {
				log.Printf("Warning: exoneration check %s attributed to test %q but test not found in summary", check.Name(), attributedTestName)
			}
			// For exoneration, we don't emit synthetic test or test case.
			// Just update the status and continue.
			continue
		}

		// When a tefmocheck fires, make a note of it in any matching failing tests by adding it to the
		// FailureReason.Errors list at both the top-level-test level and the test-case level.
		// If the check is attributed to a specific test, then only that test "matches". If it's not
		// attributed to a specific test, all failures "match".
		// Block 1: Failure reason enrichment where ever applicable.
		if to != nil && to.TestSummary != nil {
			attributedTestName := check.TestName()
			foundMatch := false
			fr := runtests.FailureReasonFromMessage(check.FailureReason())
			for i := range to.TestSummary.Tests {
				test := &to.TestSummary.Tests[i]
				if runtests.IsFailure(test.Status) {
					// Global or targeted match
					if attributedTestName == "" || test.Name == attributedTestName {
						if attributedTestName != "" {
							foundMatch = true
						}

						if fr != nil {
							// 1. Dual-write to top-level test.FailureReason.
							test.FailureReason = appendFailureReason(test.FailureReason, fr)

							// 2. Dual-write to all failing test cases.
							for j := range test.Cases {
								tc := &test.Cases[j]
								if runtests.IsFailure(tc.Status) {
									tc.FailureReason = appendFailureReason(tc.FailureReason, fr)
								}
							}
						}
					}
				}
			}
			if attributedTestName != "" && !foundMatch {
				log.Printf("Warning: targeted check %s attributed to test %q but test not found in summary", check.Name(), attributedTestName)
			}
		}

		// We run more specific checks first, so once we have our first non-flake
		// failure, we only enrich FailureReason.Errors above and skip emitting
		// further synthetic test cases or top-level check tests.
		if reachedFailure {
			continue
		}

		// Block 2: Legacy block gated on check.EmitSyntheticTestCase()
		if check.EmitSyntheticTestCase() && to != nil && to.TestSummary != nil {
			attributedTestName := check.TestName()
			foundMatch := false
			for i := range to.TestSummary.Tests {
				test := &to.TestSummary.Tests[i]
				if runtests.IsFailure(test.Status) {
					if attributedTestName == "" || test.Name == attributedTestName {
						if attributedTestName != "" {
							foundMatch = true
						}
						// SkipPassedTest() uses runtests.IsFailure(), which treats TestExonerated
						// as a failure so Block 1 still enriches FailureReason context on
						// exonerated tests. Guard synthetic FAIL sub-case emission explicitly
						// so we do not attach a failing case under an EXONERATED test suite.
						if test.Status != runtests.TestExonerated {
							test.Cases = append(test.Cases, runtests.TestCaseResult{
								DisplayName:   "tefmocheck: " + check.Name(),
								SuiteName:     "tefmocheck",
								CaseName:      check.Name(),
								Status:        runtests.TestFailure,
								FailureReason: runtests.FailureReasonFromMessage(check.FailureReason()),
							})
						}
					}
				}
			}
			if attributedTestName != "" && !foundMatch {
				log.Printf("Warning: targeted check %s attributed to test %q but test not found in summary", check.Name(), attributedTestName)
			}
		}

		if !check.EmitTopLevelTest() {
			continue
		}

		testDetails := runtests.TestDetails{
			Name:                 checkTestNamePrefix + check.Name(),
			IsTestingFailureMode: true,
			Status:               runtests.TestFailure,
			TestResult: runtests.TestResult{
				// Specify an empty slice so it gets serialized to an empty JSON
				// array instead of null.
				Cases:         []runtests.TestCaseResult{},
				FailureReason: runtests.FailureReasonFromMessage(check.FailureReason()),
			},
			StartTime: time.Now(), // needed by ResultDB
			Tags:      check.Tags(),
		}
		cat := check.Category()
		// Check if failure is an infrastructure failure.
		if cat == runtests.CategoryInfra {
			// Infra failures will have status value of "INFRA_FAIL"
			// in summary.json. This will help distinguish regular failures
			// which have status value "FAIL" from infra failures.
			testDetails.Status = runtests.TestInfraFailure
		}

		if len(outputsDir) > 0 {
			outputFile := debugPathForCheck(check)
			testDetails.OutputFiles = []string{outputFile}
			outputFileAbsPath := filepath.Join(outputsDir, outputFile)
			if err := os.MkdirAll(filepath.Dir(outputFileAbsPath), 0o777); err != nil {
				return nil, nil, err
			}
			debugText := fmt.Sprintf(
				"This is a synthetic test that was produced by the tefmocheck tool during post-processing of test results. See https://fuchsia.googlesource.com/fuchsia/+/HEAD/tools/testing/tefmocheck/README.md\n%s",
				check.DebugText())
			if err := os.WriteFile(outputFileAbsPath, []byte(debugText), 0o666); err != nil {
				return nil, nil, err
			}
		}
		for _, cof := range check.OutputFiles() {
			relPath, err := filepath.Rel(outputsDir, cof)
			if err != nil {
				return nil, nil, err
			}
			testDetails.OutputFiles = append(testDetails.OutputFiles, relPath)
		}
		checkResult := runtests.FailureModeFail
		if check.IsFlake() {
			checkResult = runtests.FailureModeFlaky
		}
		var infraDetails *runtests.InfraDetails
		if cat == runtests.CategoryInfra && check.InfraDomain() != "" {
			infraDetails = &runtests.InfraDetails{
				Domain: check.InfraDomain(),
			}
		}
		checkFailures = append(checkFailures, runtests.CheckFailure{
			Name:           check.Name(),
			Result:         checkResult,
			FailureMessage: strings.TrimSpace(check.FailureReason()),
			OutputFiles:    slices.Clone(testDetails.OutputFiles),
			Category:       cat,
			Infra:          infraDetails,
		})
		checkTests = append(checkTests, testDetails)
		if check.IsFlake() {
			if primaryFlakeCheck == nil || categoryRank(cat) > categoryRank(highestFlakeCategory) {
				highestFlakeCategory = cat
				primaryFlakeCheck = check
			}
			checkTests = append(checkTests, runtests.TestDetails{
				Name:                 checkTestNamePrefix + check.Name(),
				IsTestingFailureMode: true,
				TestResult: runtests.TestResult{
					// Specify an empty slice so it gets serialized to an empty JSON
					// array instead of null.
					Cases: []runtests.TestCaseResult{},
				},
				Status:    runtests.TestSuccess,
				StartTime: time.Now(), // needed by ResultDB
			})
			// If this check was a flake, continue to see if we get another failure.
			continue
		}
		fatalCheck = check
		reachedFailure = true
	}
	if len(checkFailures) == 0 {
		return checkTests, &runtests.FailureModeSummary{
			Result:   runtests.FailureModePass,
			Failures: []runtests.CheckFailure{},
		}, nil
	}
	failureMode := &runtests.FailureModeSummary{
		Failures: checkFailures,
	}
	// A fatal check strictly determines the shard's failure_mode category so
	// earlier non-fatal flakes cannot reclassify a real failure. Category
	// precedence only applies when every matched check was a flake.
	if fatalCheck != nil {
		failureMode.Name = fatalCheck.Name()
		failureMode.Result = runtests.FailureModeFail
		failureMode.Category = fatalCheck.Category()
		if failureMode.Category == runtests.CategoryInfra && fatalCheck.InfraDomain() != "" {
			failureMode.Infra = &runtests.InfraDetails{
				Domain: fatalCheck.InfraDomain(),
			}
		}
	} else {
		if primaryFlakeCheck != nil {
			failureMode.Name = primaryFlakeCheck.Name()
		}
		failureMode.Result = runtests.FailureModeFlaky
		failureMode.Category = highestFlakeCategory
		if failureMode.Category == runtests.CategoryInfra && primaryFlakeCheck != nil && primaryFlakeCheck.InfraDomain() != "" {
			failureMode.Infra = &runtests.InfraDetails{
				Domain: primaryFlakeCheck.InfraDomain(),
			}
		}
	}
	return checkTests, failureMode, nil
}
