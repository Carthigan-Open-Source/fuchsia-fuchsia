// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package resultdb

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	resultpb "go.chromium.org/luci/resultdb/proto/v1"
	sinkpb "go.chromium.org/luci/resultdb/sink/proto/v1"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/testing/protocmp"
	"google.golang.org/protobuf/types/known/structpb"

	"github.com/google/go-cmp/cmp"
	"github.com/google/go-cmp/cmp/cmpopts"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/integration/testsharder/metadata"
	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
)

func TestParseSummaryTests(t *testing.T) {
	const testCount = 10
	summary := createTestSummary(testCount)
	testResults, _, _ := SummaryToResultSink(summary, []*resultpb.StringPair{}, "")
	if len(testResults) != testCount {
		t.Errorf(
			"Parsed incorrect number of resultdb tests in TestSummary, got %d, want %d",
			len(testResults), testCount)
	}
	if testResults[0].TestId != "test_0" {
		t.Errorf("Incorrect TestId parsed for first suite. got %s, want test_0", testResults[0].TestId)
	}
}

func TestSetTestDetailsToResultSink(t *testing.T) {
	outputRoot := t.TempDir()
	detail := createTestDetailWithPassedAndFailedTestCase(5, 2, outputRoot)
	expectedFailureReason := "some failure reason reported by test runner"
	detail.FailureReason = runtests.FailureReasonFromMessage(expectedFailureReason)
	// include 7 owners to test truncation of owner list
	detail.Metadata = metadata.TestMetadata{
		Owners: []string{
			"testgoogler1@google.com",
			"testgoogler2@google.com",
			"testgoogler3@google.com",
			"testgoogler4@google.com",
			"testgoogler5@google.com",
			"testgoogler6@google.com",
			"testgoogler7@google.com",
		},
		ComponentID: 1478143,
	}
	extraTags := []*resultpb.StringPair{
		{Key: "key1", Value: "value1"},
	}
	result, _, _, err := testDetailsToResultSink(extraTags, detail, DetermineSubInvocationTarget(detail), outputRoot)
	if err != nil {
		t.Fatalf("Cannot parse test detail. got %s", err)
	}

	var gotErr string
	if result.FailureReason != nil && len(result.FailureReason.Errors) > 0 {
		gotErr = result.FailureReason.Errors[0].Message
	}
	if !(result.StatusV2 == resultpb.TestResult_FAILED && gotErr == expectedFailureReason) {
		t.Errorf("If a test failed, the top level test should have the reported failure reason.\n The error message is %q.\n The expected failure reason is %q.", gotErr, expectedFailureReason)
	}

	tags := make(map[string]string)
	for _, tag := range result.Tags {
		tags[tag.Key] = tag.Value
	}

	expectedTags := map[string]string{
		"key1":              "value1",
		"gn_label":          detail.GNLabel,
		"source_label":      detail.SourceLabel,
		"test_case_count":   "7",
		"affected":          "false",
		"is_top_level_test": "true",
		"owners":            "testgoogler1@google.com,testgoogler2@google.com,testgoogler3@google.com,testgoogler4@google.com,testgoogler5@google.com",
	}
	if diff := cmp.Diff(tags, expectedTags); diff != "" {
		t.Errorf("tags differ (-got +want):\n%s", diff)
	}

	if len(result.Artifacts) != 2 {
		t.Errorf("Got %d artifacts, want 2", len(result.Artifacts))
	}
	artifactNames := []string{}
	for name := range result.Artifacts {
		artifactNames = append(artifactNames, name)
	}
	sort.Strings(artifactNames)
	if diff := cmp.Diff(artifactNames, []string{"dir-1/outputfile", "dir_2/outputfile"}); diff != "" {
		t.Errorf("Diff in output files (-got +want):\n%s", diff)
	}
	expectedMetadata := resultpb.TestMetadata{
		BugComponent: &resultpb.BugComponent{
			System: &resultpb.BugComponent_IssueTracker{
				IssueTracker: &resultpb.IssueTrackerComponent{
					ComponentId: 1478143,
				},
			},
		},
	}
	if diff := cmp.Diff(result.TestMetadata.Name, expectedMetadata.Name); diff != "" {
		t.Errorf("Diff in metadata name (-got +want):\n%s", diff)
	}
	if diff := cmp.Diff(result.TestMetadata.BugComponent.GetIssueTracker().ComponentId, expectedMetadata.BugComponent.GetIssueTracker().ComponentId); diff != "" {
		t.Errorf("Diff in the bug component's component id (-got +want):\n%s", diff)
	}
}

func TestSetTestDetailsToResultSink_FailureReason_ExceedsMaxSize(t *testing.T) {
	outputRoot := t.TempDir()
	detail := createTestDetailWithPassedAndFailedTestCase(5, 200, outputRoot)
	detail.FailureReason = runtests.FailureReasonFromMessage(strings.Repeat("a", 2000))
	expectedFailureReason := strings.Repeat("a", MaxFailureReasonLength-3) + "..."
	extraTags := []*resultpb.StringPair{
		{Key: "key1", Value: "value1"},
	}
	result, _, _, err := testDetailsToResultSink(extraTags, detail, DetermineSubInvocationTarget(detail), outputRoot)
	if err != nil {
		t.Fatalf("Cannot parse test detail. got %s", err)
	}

	var gotErr string
	if result.FailureReason != nil && len(result.FailureReason.Errors) > 0 {
		gotErr = result.FailureReason.Errors[0].Message
	}
	if !(result.StatusV2 == resultpb.TestResult_FAILED && gotErr == expectedFailureReason) {
		t.Errorf("If a test failed, the top level test should have the reported failure reason truncated.\n The error message is %q.\n The expected failure reason is %q.", gotErr, expectedFailureReason)
	}

	tags := make(map[string]string)
	for _, tag := range result.Tags {
		tags[tag.Key] = tag.Value
	}

	expectedTags := map[string]string{
		"key1":              "value1",
		"gn_label":          detail.GNLabel,
		"source_label":      detail.SourceLabel,
		"test_case_count":   "205",
		"affected":          "false",
		"is_top_level_test": "true",
	}
	if diff := cmp.Diff(tags, expectedTags); diff != "" {
		t.Errorf("tags differ (-got +want):\n%s", diff)
	}

	if len(result.Artifacts) != 2 {
		t.Errorf("Got %d artifacts, want 2", len(result.Artifacts))
	}
	artifactNames := []string{}
	for name := range result.Artifacts {
		artifactNames = append(artifactNames, name)
	}
	sort.Strings(artifactNames)
	if diff := cmp.Diff(artifactNames, []string{"dir-1/outputfile", "dir_2/outputfile"}); diff != "" {
		t.Errorf("Diff in output files (-got +want):\n%s", diff)
	}
}

func TestSetTestDetailsToResultSink_NonSuccessCases(t *testing.T) {
	outputRoot := t.TempDir()

	tests := []struct {
		name                  string
		detail                runtests.TestDetails
		expectedFailureReason string
	}{
		{
			name: "mixed_failure_and_skipped_with_reason",
			detail: runtests.TestDetails{
				Name:        "foo",
				GNLabel:     "some label",
				SourceLabel: "some source label",
				Status:      runtests.TestFailure,
				TestResult: runtests.TestResult{
					OutputDir:     "foo",
					FailureReason: runtests.FailureReasonFromMessage("some failure reason reported by test runner"),
					Cases: []runtests.TestCaseResult{
						{CaseName: "failed_case", Status: runtests.TestFailure},
						{CaseName: "skipped_with_reason", Status: runtests.TestSkipped},
						{CaseName: "skipped_without_reason", Status: runtests.TestSkipped},
					},
				},
			},
			expectedFailureReason: "some failure reason reported by test runner",
		},
		{
			name: "all_skipped_some_with_reason",
			detail: runtests.TestDetails{
				Name:        "foo",
				GNLabel:     "some label",
				SourceLabel: "some source label",
				Status:      runtests.TestSkipped,
				TestResult: runtests.TestResult{
					OutputDir: "foo",
					Cases: []runtests.TestCaseResult{
						{CaseName: "skipped_1", Status: runtests.TestSkipped},
						{CaseName: "skipped_2", Status: runtests.TestSkipped},
					},
				},
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			extraTags := []*resultpb.StringPair{}
			result, _, _, err := testDetailsToResultSink(extraTags, &tc.detail, DetermineSubInvocationTarget(&tc.detail), outputRoot)
			if err != nil {
				t.Fatalf("Cannot parse test detail: %s", err)
			}

			if tc.expectedFailureReason == "" {
				if result.FailureReason != nil {
					t.Errorf("got FailureReason %+v, want nil", result.FailureReason)
				}
			} else {
				if result.FailureReason == nil {
					t.Fatalf("Expected FailureReason to be non-nil")
				}
				var gotErr string
				if len(result.FailureReason.Errors) > 0 {
					gotErr = result.FailureReason.Errors[0].Message
				}
				if gotErr != tc.expectedFailureReason {
					t.Errorf("got failure reason %q, want %q", gotErr, tc.expectedFailureReason)
				}
			}
		})
	}
}

func TestSetTestCaseToResultSink(t *testing.T) {
	outputRoot := t.TempDir()
	detail := createTestDetailWithTestCase(5, outputRoot)
	detail.Metadata = metadata.TestMetadata{
		Owners: []string{
			"testgoogler1@google.com",
			"testgoogler2@google.com",
			"testgoogler3@google.com",
			"testgoogler4@google.com",
			"testgoogler5@google.com",
			"testgoogler6@google.com",
			"testgoogler7@google.com",
		},
		ComponentID: 1478143,
	}
	results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(results) != 5 {
		t.Errorf("Got %d test case results, want 5", len(results))
	}

	for i, result := range results {
		tags := make(map[string]string)
		for _, tag := range result.Tags {
			tags[tag.Key] = tag.Value
		}
		expectedTags := map[string]string{
			"affected":     "false",
			"format":       detail.Cases[i].Format,
			"gn_label":     detail.GNLabel,
			"is_test_case": "true",
			"key1":         "value1",
			"owners":       "testgoogler1@google.com,testgoogler2@google.com,testgoogler3@google.com,testgoogler4@google.com,testgoogler5@google.com",
			"source_label": detail.SourceLabel,
		}
		if diff := cmp.Diff(tags, expectedTags); diff != "" {
			t.Errorf("tags differ (-got +want):\n%s", diff)
		}
		if len(result.Artifacts) != 2 {
			t.Errorf("Got %d artifacts for test case %d, want 2", len(result.Artifacts), i+1)
		}
		artifactNames := []string{}
		for name := range result.Artifacts {
			artifactNames = append(artifactNames, name)
		}
		sort.Strings(artifactNames)
		if diff := cmp.Diff(artifactNames, []string{"case/outputfile1", "case/outputfile2"}); diff != "" {
			t.Errorf("Diff in output files (-got +want):\n%s", diff)
		}
		expectedMetadata := resultpb.TestMetadata{
			Name: detail.Cases[i].DisplayName,
			BugComponent: &resultpb.BugComponent{
				System: &resultpb.BugComponent_IssueTracker{
					IssueTracker: &resultpb.IssueTrackerComponent{
						ComponentId: 1478143,
					},
				},
			},
		}
		if diff := cmp.Diff(result.TestMetadata.Name, expectedMetadata.Name); diff != "" {
			t.Errorf("Diff in metadata name (-got +want):\n%s", diff)
		}
		if diff := cmp.Diff(result.TestMetadata.BugComponent.GetIssueTracker().ComponentId, expectedMetadata.BugComponent.GetIssueTracker().ComponentId); diff != "" {
			t.Errorf("Diff in the bug component's component id (-got +want):\n%s", diff)
		}
	}
}

func TestSetTestCaseToResultSink_WithFailureReason(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:      "foo",
		Status:    runtests.TestFailure,
		StartTime: time.Now(),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{
					DisplayName: "foo/bar_failed",
					SuiteName:   "foo",
					CaseName:    "bar_failed",
					Status:      runtests.TestFailure,
					Format:      "Rust",
					FailureReason: &runtests.FailureReason{
						Errors: []*runtests.FailureReasonError{
							{Message: "error message 1"},
							{Message: "error message 2"},
						},
					},
				},
			},
		},
	}

	results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(results) != 1 {
		t.Fatalf("Got %d test case results, want 1", len(results))
	}

	res := results[0]
	if res.FailureReason == nil {
		t.Fatalf("Expected FailureReason to be non-nil")
	}
	if len(res.FailureReason.Errors) != 2 {
		t.Fatalf("got %d Errors, want 2", len(res.FailureReason.Errors))
	}
	if res.FailureReason.Errors[0].Message != "error message 1" || res.FailureReason.Errors[1].Message != "error message 2" {
		t.Errorf("unexpected error messages: %v", res.FailureReason.Errors)
	}
}

func TestSetTestCaseToResultSink_WithFailureReason_DefaultKind(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:      "foo",
		Status:    runtests.TestFailure,
		StartTime: time.Now(),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{
					DisplayName: "foo/bar_failed",
					SuiteName:   "foo",
					CaseName:    "bar_failed",
					Status:      runtests.TestAborted, // Should default kind to TIMEOUT
					Format:      "Rust",
					FailureReason: &runtests.FailureReason{
						Errors: []*runtests.FailureReasonError{
							{Message: "timeout error message"},
						},
					},
				},
				{
					DisplayName:   "foo/bar_crash",
					SuiteName:     "foo",
					CaseName:      "bar_crash",
					Status:        runtests.TestInfraFailure, // Should default kind to CRASH
					Format:        "Rust",
					FailureReason: runtests.FailureReasonFromMessage("infra failure message"),
				},
			},
		},
	}

	results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(results) != 2 {
		t.Fatalf("Got %d test case results, want 2", len(results))
	}

	res0 := results[0]
	if res0.FailureReason == nil {
		t.Fatalf("Expected res0 FailureReason to be non-nil")
	}
	if res0.FailureReason.Kind != resultpb.FailureReason_TIMEOUT {
		t.Errorf("got Kind = %v, want %v", res0.FailureReason.Kind, resultpb.FailureReason_TIMEOUT)
	}
	if len(res0.FailureReason.Errors) != 1 || res0.FailureReason.Errors[0].Message != "timeout error message" {
		t.Errorf("unexpected res0 errors: %v", res0.FailureReason.Errors)
	}

	res1 := results[1]
	if res1.FailureReason == nil {
		t.Fatalf("Expected res1 FailureReason to be non-nil")
	}
	if res1.FailureReason.Kind != resultpb.FailureReason_CRASH {
		t.Errorf("got Kind = %v, want %v", res1.FailureReason.Kind, resultpb.FailureReason_CRASH)
	}
	if len(res1.FailureReason.Errors) != 1 || res1.FailureReason.Errors[0].Message != "infra failure message" {
		t.Errorf("unexpected res1 errors: %v", res1.FailureReason.Errors)
	}
}

func TestTestDetailsToResultSink_PanicsOnNilErrorsInCases(t *testing.T) {
	defer func() {
		if r := recover(); r == nil {
			t.Errorf("expected panic when error in slice is nil")
		}
	}()

	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:      "foo",
		Status:    runtests.TestFailure,
		StartTime: time.Now(),
		TestResult: runtests.TestResult{
			FailureReason: &runtests.FailureReason{
				Errors: []*runtests.FailureReasonError{
					nil,
					{Message: "first valid error"},
				},
			},
		},
	}

	_, _, _, _ = testDetailsToResultSink([]*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), outputRoot)
}

func TestToResultDBFailureReason_PanicsOnNilError(t *testing.T) {
	defer func() {
		if r := recover(); r == nil {
			t.Errorf("expected panic when error in slice is nil")
		}
	}()

	fr := &runtests.FailureReason{
		Errors: []*runtests.FailureReasonError{
			{Message: "valid error 1"},
			nil,
		},
	}

	_ = toResultDBFailureReason(fr, resultpb.FailureReason_ORDINARY)
}

func TestToResultDBFailureReason_SkipsEmptyMessage(t *testing.T) {
	fr := &runtests.FailureReason{
		Errors: []*runtests.FailureReasonError{
			{Message: "valid error 1"},
			{Message: ""},
			{Message: "valid error 2"},
		},
	}

	res := toResultDBFailureReason(fr, resultpb.FailureReason_ORDINARY)
	if len(res.Errors) != 2 {
		t.Fatalf("got %d errors, want 2", len(res.Errors))
	}
	if res.Errors[0].Message != "valid error 1" || res.Errors[1].Message != "valid error 2" {
		t.Errorf("got errors %+v, want ['valid error 1', 'valid error 2']", res.Errors)
	}
}

func TestToResultDBFailureReason_Truncation(t *testing.T) {
	// 1. Test message (>1024B) truncation
	fr := &runtests.FailureReason{
		Errors: []*runtests.FailureReasonError{
			{
				Message: strings.Repeat("m", 1500),
			},
		},
	}
	res := toResultDBFailureReason(fr, resultpb.FailureReason_ORDINARY)
	if len(res.Errors) != 1 {
		t.Fatalf("got %d errors, want 1", len(res.Errors))
	}
	if len(res.Errors[0].Message) != MaxFailureReasonLength {
		t.Errorf("got message len %d, want %d", len(res.Errors[0].Message), MaxFailureReasonLength)
	}
	if !strings.HasSuffix(res.Errors[0].Message, "...") {
		t.Errorf("expected message to end with '...'")
	}

	// 2. Test total error list size (>16KB) truncation
	frList := &runtests.FailureReason{}
	for i := 0; i < 20; i++ {
		frList.Errors = append(frList.Errors, &runtests.FailureReasonError{
			Message: strings.Repeat("e", 1000),
		})
	}
	resList := toResultDBFailureReason(frList, resultpb.FailureReason_ORDINARY)
	if proto.Size(resList) > MaxFailureReasonTotalSize {
		t.Errorf("got proto size %d, want <= %d", proto.Size(resList), MaxFailureReasonTotalSize)
	}
	if resList.TruncatedErrorsCount == 0 {
		t.Errorf("expected TruncatedErrorsCount > 0 when exceeding 16KB limit")
	}
	if len(resList.Errors)+int(resList.TruncatedErrorsCount) != 20 {
		t.Errorf("got %d kept errors + %d truncated errors, want 20 total", len(resList.Errors), resList.TruncatedErrorsCount)
	}
}

// mustParseProperties parses a JSON object into a properties struct, so that
// expectations can be written as the JSON that ResultDB ultimately exports.
func mustParseProperties(t *testing.T, properties string) *structpb.Struct {
	t.Helper()
	parsed := &structpb.Struct{}
	if err := protojson.Unmarshal([]byte(properties), parsed); err != nil {
		t.Fatalf("Cannot parse properties %q: %s", properties, err)
	}
	return parsed
}

func TestTestDetailProperties(t *testing.T) {
	detail := &runtests.TestDetails{
		Name:        "foo",
		GNLabel:     "//src/foo:foo-tests(//build/toolchain/fuchsia:x64)",
		SourceLabel: "//src/foo:foo-tests",
		Affected:    true,
		Tags:        []build.TestTag{{Key: "scope", Value: "hermetic"}},
		// Include 7 owners to verify that the owner list is not truncated,
		// unlike the owners tag.
		Metadata: metadata.TestMetadata{
			Owners: []string{
				"testgoogler1@google.com",
				"testgoogler2@google.com",
				"testgoogler3@google.com",
				"testgoogler4@google.com",
				"testgoogler5@google.com",
				"testgoogler6@google.com",
				"testgoogler7@google.com",
			},
		},
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{CaseName: "bar_0"}, {CaseName: "bar_1"}, {CaseName: "bar_2"},
			},
		},
	}
	buildTags := []*resultpb.StringPair{
		{Key: "builder", Value: "core.x64-release"},
		{Key: "board", Value: "x64"},
	}

	got, _ := testDetailProperties(detail, buildTags)

	want := mustParseProperties(t, `{
		"gn_label": "//src/foo:foo-tests(//build/toolchain/fuchsia:x64)",
		"source_label": "//src/foo:foo-tests",
		"test_case_count": 3,
		"affected": true,
		"owners": [
			"testgoogler1@google.com",
			"testgoogler2@google.com",
			"testgoogler3@google.com",
			"testgoogler4@google.com",
			"testgoogler5@google.com",
			"testgoogler6@google.com",
			"testgoogler7@google.com"
		],
		"tags": {"scope": "hermetic"},
		"build": {"builder": "core.x64-release", "board": "x64"}
	}`)
	if diff := cmp.Diff(want, got, protocmp.Transform()); diff != "" {
		t.Errorf("Properties differ (-want +got):\n%s", diff)
	}
}

func TestTestCaseProperties(t *testing.T) {
	detail := &runtests.TestDetails{
		Name:        "foo",
		GNLabel:     "//src/foo:foo_test(//build/toolchain:x64)",
		SourceLabel: "//src/foo:foo_test",
		Affected:    true,
		Metadata:    metadata.TestMetadata{Owners: []string{"testgoogler1@google.com"}},
		Tags: []build.TestTag{
			{Key: "cpu", Value: "x64"},
			{Key: "scope", Value: "hermetic"},
			{Key: "key1", Value: "suite_value"},
		},
	}
	testCase := runtests.TestCaseResult{
		DisplayName: "foo/bar_0",
		SuiteName:   "foo",
		CaseName:    "bar_0",
		Format:      "Rust",
		Tags:        []build.TestTag{{Key: "key1", Value: "value1"}},
	}
	buildTags := []*resultpb.StringPair{{Key: "builder", Value: "core.x64-release"}}

	got, gotTags := testCaseProperties(testCase.Format, testCase.Tags, detail, buildTags)

	want := mustParseProperties(t, `{
		"gn_label": "//src/foo:foo_test(//build/toolchain:x64)",
		"source_label": "//src/foo:foo_test",
		"affected": true,
		"format": "Rust",
		"owners": ["testgoogler1@google.com"],
		"tags": {"cpu": "x64", "scope": "hermetic", "key1": "value1"},
		"build": {"builder": "core.x64-release"}
	}`)
	if diff := cmp.Diff(want, got, protocmp.Transform()); diff != "" {
		t.Errorf("Properties differ (-want +got):\n%s", diff)
	}

	wantTags := []*resultpb.StringPair{
		{Key: "is_test_case", Value: "true"},
		{Key: "gn_label", Value: "//src/foo:foo_test(//build/toolchain:x64)"},
		{Key: "source_label", Value: "//src/foo:foo_test"},
		{Key: "affected", Value: "true"},
		{Key: "format", Value: "Rust"},
		{Key: "owners", Value: "testgoogler1@google.com"},
		{Key: "builder", Value: "core.x64-release"},
		{Key: "cpu", Value: "x64"},
		{Key: "scope", Value: "hermetic"},
		{Key: "key1", Value: "suite_value"},
		{Key: "key1", Value: "value1"},
	}
	sortTags := cmpopts.SortSlices(func(a, b *resultpb.StringPair) bool {
		if a.Key != b.Key {
			return a.Key < b.Key
		}
		return a.Value < b.Value
	})
	if diff := cmp.Diff(wantTags, gotTags, protocmp.Transform(), sortTags); diff != "" {
		t.Errorf("Tags differ (-want +got):\n%s", diff)
	}
}

func TestTestCaseProperties_DoesNotInheritSuiteExonerationTags(t *testing.T) {
	detail := &runtests.TestDetails{
		Name:        "foo",
		GNLabel:     "//src/foo:foo_test(//build/toolchain:x64)",
		SourceLabel: "//src/foo:foo_test",
		Tags: []build.TestTag{
			{Key: "scope", Value: "hermetic"},
			{Key: "luci_exoneration_v2_dry_run", Value: "false"},
		},
	}

	// 1. A failing case with its own exoneration tags should only have its
	// case-level exoneration tags, not the suite's "false" tag.
	failedCaseTags := []build.TestTag{
		{Key: "luci_exoneration_v2_dry_run", Value: "true"},
		{Key: "luci_exoneration_v2_flake_rate", Value: "true"},
	}
	gotProps, gotTags := testCaseProperties("Rust", failedCaseTags, detail, nil)
	wantProps := mustParseProperties(t, `{
		"gn_label": "//src/foo:foo_test(//build/toolchain:x64)",
		"source_label": "//src/foo:foo_test",
		"affected": false,
		"format": "Rust",
		"tags": {
			"scope": "hermetic",
			"luci_exoneration_v2_dry_run": "true",
			"luci_exoneration_v2_flake_rate": "true"
		}
	}`)
	if diff := cmp.Diff(wantProps, gotProps, protocmp.Transform()); diff != "" {
		t.Errorf("Failed case properties differ (-want +got):\n%s", diff)
	}
	var dryRunTagValues []string
	for _, tag := range gotTags {
		if tag.Key == "luci_exoneration_v2_dry_run" {
			dryRunTagValues = append(dryRunTagValues, tag.Value)
		}
	}
	if diff := cmp.Diff([]string{"true"}, dryRunTagValues); diff != "" {
		t.Errorf("Failed case luci_exoneration_v2_dry_run tags differ (-want +got):\n%s", diff)
	}

	// 2. A passing/skipped case with no case-level exoneration tags should not
	// inherit any luci_exoneration_v2_* tags from the suite.
	gotPassProps, gotPassTags := testCaseProperties("Rust", nil, detail, nil)
	wantPassProps := mustParseProperties(t, `{
		"gn_label": "//src/foo:foo_test(//build/toolchain:x64)",
		"source_label": "//src/foo:foo_test",
		"affected": false,
		"format": "Rust",
		"tags": {"scope": "hermetic"}
	}`)
	if diff := cmp.Diff(wantPassProps, gotPassProps, protocmp.Transform()); diff != "" {
		t.Errorf("Passing case properties differ (-want +got):\n%s", diff)
	}
	for _, tag := range gotPassTags {
		if strings.HasPrefix(tag.Key, "luci_exoneration_v2_") {
			t.Errorf("Passing case unexpectedly inherited suite exoneration tag: %+v", tag)
		}
	}
}

func TestPropertiesFreeFormTags(t *testing.T) {
	// Tags are reported as a repeated list, so the same key may appear more
	// than once, and keys may be empty.
	detail := &runtests.TestDetails{
		Name: "foo",
		Tags: []build.TestTag{
			{Key: "test_outcome", Value: "PASSED"},
			{Key: "test_outcome", Value: "FAILED"},
			{Key: "", Value: "tag without a key"},
		},
	}

	properties, tags := testDetailProperties(detail, nil)

	// The last value for a key wins, tags without a key are dropped, and the
	// build metadata is omitted entirely when there is none.
	want := mustParseProperties(t, `{
		"gn_label": "",
		"source_label": "",
		"test_case_count": 0,
		"affected": false,
		"tags": {"test_outcome": "FAILED"}
	}`)
	if diff := cmp.Diff(want, properties, protocmp.Transform()); diff != "" {
		t.Errorf("Properties differ (-want +got):\n%s", diff)
	}

	// The tags report the same metadata, but, being a repeated list, they keep
	// every value of a repeated key. They are unordered, so compare them as a
	// set.
	wantTags := []*resultpb.StringPair{
		{Key: "is_top_level_test", Value: "true"},
		{Key: "gn_label", Value: ""},
		{Key: "source_label", Value: ""},
		{Key: "test_case_count", Value: "0"},
		{Key: "affected", Value: "false"},
		{Key: "test_outcome", Value: "PASSED"},
		{Key: "test_outcome", Value: "FAILED"},
	}
	sortTags := cmpopts.SortSlices(func(a, b *resultpb.StringPair) bool {
		if a.Key != b.Key {
			return a.Key < b.Key
		}
		return a.Value < b.Value
	})
	if diff := cmp.Diff(wantTags, tags, protocmp.Transform(), sortTags); diff != "" {
		t.Errorf("Tags differ (-want +got):\n%s", diff)
	}
}

func TestPropertiesSizeLimit(t *testing.T) {
	// Both of these are far larger than the properties size limit on their own.
	testTags := []build.TestTag{}
	buildTags := []*resultpb.StringPair{}
	for i := 0; i < MaxPropertiesSize/1024; i++ {
		testTags = append(testTags, build.TestTag{
			Key: fmt.Sprintf("test_tag_%d", i), Value: strings.Repeat("t", 1024),
		})
		buildTags = append(buildTags, &resultpb.StringPair{
			Key: fmt.Sprintf("build_tag_%d", i), Value: strings.Repeat("b", 1024),
		})
	}

	t.Run("OversizedTags", func(t *testing.T) {
		detail := &runtests.TestDetails{Name: "foo", Tags: testTags}
		got, _ := testDetailProperties(detail, []*resultpb.StringPair{{Key: "builder", Value: "core.x64-release"}})
		if got != nil {
			t.Errorf("Got properties of %d bytes, want nil", proto.Size(got))
		}
	})

	t.Run("OversizedBuildMetadata", func(t *testing.T) {
		detail := &runtests.TestDetails{Name: "foo"}
		got, _ := testDetailProperties(detail, buildTags)
		if got != nil {
			t.Errorf("Got properties of %d bytes, want nil", proto.Size(got))
		}
	})

	t.Run("OversizedControlledProperties", func(t *testing.T) {
		detail := &runtests.TestDetails{
			Name:    "foo",
			GNLabel: strings.Repeat("l", MaxPropertiesSize+1),
		}
		if got, _ := testDetailProperties(detail, nil); got != nil {
			t.Errorf("Got properties of %d bytes, want nil", proto.Size(got))
		}
	})

	t.Run("WithinLimit", func(t *testing.T) {
		detail := &runtests.TestDetails{
			Name: "foo",
			Tags: []build.TestTag{{Key: "scope", Value: "hermetic"}},
		}
		got, _ := testDetailProperties(detail, []*resultpb.StringPair{{Key: "builder", Value: "core.x64-release"}})
		if got == nil {
			t.Fatal("Got nil properties, want them to be reported")
		}
		for _, key := range []string{"tags", "build"} {
			if _, ok := got.Fields[key]; !ok {
				t.Errorf("Got no %q properties, want them to be kept", key)
			}
		}
	})
}

func TestPropertiesReportedInResults(t *testing.T) {
	outputRoot := t.TempDir()
	detail := createTestDetailWithTestCase(1, outputRoot)
	buildTags := []*resultpb.StringPair{{Key: "builder", Value: "core.x64-release"}}

	// The builder must stay queryable after the migration to properties, since
	// Milo regression pages rely on it. See b/527958920.
	assertBuilderReported := func(t *testing.T, result *sinkpb.TestResult) {
		t.Helper()
		gotBuild := result.Properties.GetFields()["build"].GetStructValue()
		if got := gotBuild.GetFields()["builder"].GetStringValue(); got != "core.x64-release" {
			t.Errorf("Got builder property %q, want core.x64-release", got)
		}
		// The tags are still reported alongside the properties until all the
		// downstream consumers have migrated.
		for _, tag := range result.Tags {
			if tag.Key == "builder" && tag.Value == "core.x64-release" {
				return
			}
		}
		t.Errorf("Got tags %v, want a builder tag", result.Tags)
	}

	// The suite and test case hierarchy is reported as a legacy tag only, since
	// ResultDB already models it. See b/527958757.
	assertTagReported := func(t *testing.T, result *sinkpb.TestResult, key string) {
		t.Helper()
		for _, tag := range result.Tags {
			if tag.Key == key && tag.Value == "true" {
				return
			}
		}
		t.Errorf("Got tags %v, want a %q tag", result.Tags, key)
	}

	result, _, _, err := testDetailsToResultSink(buildTags, detail, DetermineSubInvocationTarget(detail), outputRoot)
	if err != nil {
		t.Fatalf("Cannot parse test detail. got %s", err)
	}
	assertTagReported(t, result, "is_top_level_test")
	if _, ok := result.Properties.GetFields()["is_top_level_test"]; ok {
		t.Error("Got an is_top_level_test property, want it to be reported as a tag only")
	}
	assertBuilderReported(t, result)

	caseResults, _, _ := testCaseToResultSink(detail.Cases, buildTags, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(caseResults) != 1 {
		t.Fatalf("Got %d test case results, want 1", len(caseResults))
	}
	assertTagReported(t, caseResults[0], "is_test_case")
	if _, ok := caseResults[0].Properties.GetFields()["is_test_case"]; ok {
		t.Error("Got an is_test_case property, want it to be reported as a tag only")
	}
	assertBuilderReported(t, caseResults[0])
}

func createTestSummary(testCount int) *runtests.TestSummary {
	t := []runtests.TestDetails{}
	for i := 0; i < testCount; i++ {
		t = append(t, runtests.TestDetails{
			Name:                 fmt.Sprintf("test_%d", i),
			GNLabel:              "some label",
			SourceLabel:          "some source label",
			TestResult:           runtests.TestResult{OutputFiles: []string{"some file path"}},
			Status:               runtests.TestSuccess,
			StartTime:            time.Now(),
			DurationMillis:       39797,
			IsTestingFailureMode: false,
		})
	}
	return &runtests.TestSummary{Tests: t}
}

func createTestDetailWithTestCase(testCase int, outputRoot string) *runtests.TestDetails {
	t := []runtests.TestCaseResult{}
	if outputRoot != "" {
		for _, f := range []string{"foo/dir-1/outputfile", "foo/dir#2/outputfile", "foo/case/outputfile1", "foo/case/outputfile2"} {
			outputfile := filepath.Join(outputRoot, f)
			os.MkdirAll(filepath.Dir(outputfile), os.ModePerm)
			os.WriteFile(outputfile, []byte("output"), os.ModePerm)
		}
	}
	for i := 0; i < testCase; i++ {
		t = append(t, runtests.TestCaseResult{
			DisplayName: fmt.Sprintf("foo/bar_%d", i),
			SuiteName:   "foo",
			CaseName:    fmt.Sprintf("bar_%d", i),
			Status:      runtests.TestSuccess,
			Format:      "Rust",
			OutputFiles: []string{"case/outputfile1", "case/outputfile2"},
			Tags:        []build.TestTag{{"key1", "value1"}},
		})
	}
	return &runtests.TestDetails{
		Name:        "foo",
		GNLabel:     "some label",
		SourceLabel: "some source label",
		TestResult: runtests.TestResult{
			OutputFiles: []string{"dir-1/outputfile", "dir#2/outputfile"},
			OutputDir:   "foo",
			Cases:       t,
		},
		Status:               runtests.TestSuccess,
		StartTime:            time.Now(),
		DurationMillis:       39797,
		IsTestingFailureMode: false,
	}
}

func createTestDetailWithPassedAndFailedTestCase(passedTestCase int, failedTestCase int, outputRoot string) *runtests.TestDetails {
	t := []runtests.TestCaseResult{}
	if outputRoot != "" {
		for _, f := range []string{"dir-1/outputfile", "dir#2/outputfile", "case/outputfile1", "case/outputfile2"} {
			outputfile := filepath.Join(outputRoot, f)
			os.MkdirAll(filepath.Dir(outputfile), os.ModePerm)
			os.WriteFile(outputfile, []byte("output"), os.ModePerm)
		}
	}
	for i := 0; i < passedTestCase; i++ {
		t = append(t, runtests.TestCaseResult{
			DisplayName: fmt.Sprintf("foo/bar_%d", i),
			SuiteName:   "foo",
			CaseName:    fmt.Sprintf("bar_%d", i),
			Status:      runtests.TestSuccess,
			Format:      "Rust",
			OutputFiles: []string{"case/outputfile1", "case/outputfile2"},
			Tags:        []build.TestTag{{"key1", "value1"}},
		})
	}
	for i := 0; i < failedTestCase; i++ {
		t = append(t, runtests.TestCaseResult{
			DisplayName: fmt.Sprintf("foo/bar_%d", i),
			SuiteName:   "foo",
			CaseName:    fmt.Sprintf("bar_%d", i),
			Status:      runtests.TestFailure,
			Format:      "Rust",
			OutputFiles: []string{"case/outputfile1", "case/outputfile2"},
			Tags:        []build.TestTag{{"key1", "value1"}},
		})
	}
	finalResult := runtests.TestSuccess
	if failedTestCase > 0 {
		finalResult = runtests.TestFailure
	}
	return &runtests.TestDetails{
		Name:        "foo",
		GNLabel:     "some label",
		SourceLabel: "some source label",
		TestResult: runtests.TestResult{
			OutputFiles: []string{"dir-1/outputfile", "dir#2/outputfile"},
			Cases:       t,
		},
		Status:               finalResult,
		StartTime:            time.Now(),
		DurationMillis:       39797,
		IsTestingFailureMode: false,
	}
}

func TestIsReadable(t *testing.T) {
	if r := isReadable(""); r {
		t.Errorf("Empty string cannot be readable. got %t, want false", r)
	}
	if r := isReadable(*testDataDir); r {
		t.Errorf("Directory should not be readable. got %t, want false", r)
	}
	luciCtx := filepath.Join(*testDataDir, "lucictx.json")
	if r := isReadable(luciCtx); !r {
		t.Errorf("File %v should be readable. got %t, want true", luciCtx, r)
	}
}

func TestInvocationLevelArtifacts(t *testing.T) {
	invocationLogs := []string{"syslog.txt", "serial_log.txt", "nonexistent_log.txt"}
	artifacts := InvocationLevelArtifacts(*testDataDir, invocationLogs)
	foundSyslog := false
	foundSerial := false
	for logName := range artifacts {
		switch logName {
		case "syslog.txt":
			foundSyslog = true
		case "serial_log.txt":
			foundSerial = true
		default:
			t.Errorf("Found unexpected log (%s), expect only syslog.txt or serial_log.txt", logName)
		}
	}
	if !foundSyslog {
		t.Errorf("Did not find syslog.txt in output")
	}
	if !foundSerial {
		t.Errorf("Did not find serial_log.txt in output")
	}
}

func TestTruncateString(t *testing.T) {
	testCases := []struct {
		testStr string
		want    string
		limit   int // bytes
	}{
		{
			testStr: "ab£cdefg",
			want:    "",
			limit:   1,
		}, {
			testStr: "ab£cdefg",
			want:    "ab...",
			limit:   5,
		}, {
			testStr: "ab£cdefg",
			want:    "ab...",
			limit:   6,
		}, {
			testStr: "ab£cdefg",
			want:    "ab£...",
			limit:   7,
		}, {
			testStr: "♥LoveFuchsia",
			want:    "",
			limit:   3,
		}, {
			testStr: "♥LoveFuchsia",
			want:    "",
			limit:   4,
		}, {
			testStr: "♥LoveFuchsia",
			want:    "",
			limit:   5,
		}, {
			testStr: "♥LoveFuchsia",
			want:    "♥...",
			limit:   6,
		}, {
			testStr: "♥LoveFuchsia",
			want:    "♥L...",
			limit:   7,
		}, {
			testStr: "♥LoveFuchsia",
			want:    "♥LoveFuc...",
			limit:   13,
		}, {
			testStr: "♥LoveFuchsia",
			want:    "♥LoveFuchsia",
			limit:   14,
		}, {
			testStr: "♥LoveFuchsia",
			want:    "♥LoveFuchsia",
			limit:   100,
		},
	}
	for _, tc := range testCases {
		r := truncateString(tc.testStr, tc.limit)
		if r != tc.want {
			t.Errorf("TestTruncateString failed for input: %q(%d), got %q, want %q",
				tc.testStr, tc.limit, r, tc.want)
		}
	}
}

func TestExoneratedTestCase(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:      "foo",
		Status:    runtests.TestFailure,
		StartTime: time.Now(),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{
					DisplayName:   "foo/bar_exonerated",
					SuiteName:     "foo",
					CaseName:      "bar_exonerated",
					Status:        runtests.TestExonerated,
					Format:        "Rust",
					FailureReason: runtests.FailureReasonFromMessage("Flaky test instance"),
				},
				{
					DisplayName: "foo/bar_passed",
					SuiteName:   "foo",
					CaseName:    "bar_passed",
					Status:      runtests.TestSuccess,
					Format:      "Rust",
				},
			},
		},
	}

	results, exonerations, skipped := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)

	if len(results) != 2 {
		t.Fatalf("Got %d test case results, want 2", len(results))
	}
	if len(skipped) != 0 {
		t.Errorf("Got skipped tests %v, want 0", skipped)
	}
	if len(exonerations) != 1 {
		t.Fatalf("Got %d exonerations, want 1", len(exonerations))
	}

	// Verify the first result is the exonerated one (FAILED)
	exoneratedCaseResult := results[0]
	if exoneratedCaseResult.TestId != "foo/foo:bar_exonerated" {
		t.Errorf("Unexpected TestId for exonerated case: %s", exoneratedCaseResult.TestId)
	}
	if exoneratedCaseResult.StatusV2 != resultpb.TestResult_FAILED {
		t.Errorf("Exonerated case result status should be FAILED, got: %s", exoneratedCaseResult.StatusV2)
	}
	if exoneratedCaseResult.FailureReason == nil || len(exoneratedCaseResult.FailureReason.Errors) == 0 {
		t.Fatalf("Exonerated case result should have FailureReason")
	}
	if exoneratedCaseResult.FailureReason.Errors[0].Message != "Flaky test instance" {
		t.Errorf("Unexpected FailureReason message: %s", exoneratedCaseResult.FailureReason.Errors[0].Message)
	}

	// Verify the second result is the passed one (PASSED)
	passedCaseResult := results[1]
	if passedCaseResult.TestId != "foo/foo:bar_passed" {
		t.Errorf("Unexpected TestId for passed case: %s", passedCaseResult.TestId)
	}
	if passedCaseResult.StatusV2 != resultpb.TestResult_PASSED {
		t.Errorf("Passed case result status should be PASSED, got: %s", passedCaseResult.StatusV2)
	}
	if passedCaseResult.FailureReason != nil {
		t.Errorf("Passed case result should not have FailureReason, got: %+v", passedCaseResult.FailureReason)
	}

	// Verify that the exoneration maps to the exact test case ID
	exoneration := exonerations[0]
	if exoneration.TestId != "foo/foo:bar_exonerated" {
		t.Errorf("Exoneration maps to incorrect TestId: got %s, want foo/foo:bar_exonerated", exoneration.TestId)
	}
	if exoneration.Reason != resultpb.ExonerationReason_OCCURS_ON_OTHER_CLS {
		t.Errorf("Unexpected Exoneration reason: got %v, want OCCURS_ON_OTHER_CLS", exoneration.Reason)
	}
	if !strings.Contains(exoneration.ExplanationHtml, "bar_exonerated") {
		t.Errorf("ExplanationHtml does not name the testcase: got %q", exoneration.ExplanationHtml)
	}

	// Custom ExonerationExplanation overrides the default and is HTML-escaped.
	detail.Cases[0].ExonerationExplanation = "Exonerated by LUCI Analysis <flake_rate & failure_rate>."
	_, customExonerations, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(customExonerations) != 1 {
		t.Fatalf("Got %d custom exonerations, want 1", len(customExonerations))
	}
	wantHTML := "Exonerated by LUCI Analysis &lt;flake_rate &amp; failure_rate&gt;."
	if customExonerations[0].ExplanationHtml != wantHTML {
		t.Errorf("custom ExplanationHtml = %q, want %q", customExonerations[0].ExplanationHtml, wantHTML)
	}

	// Oversized ExonerationExplanation is truncated to MaxExplanationHTMLLength without splitting HTML entities.
	detail.Cases[0].ExonerationExplanation = strings.Repeat("a", MaxExplanationHTMLLength-5) + "<<<<"
	_, truncatedExonerations, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(truncatedExonerations) != 1 {
		t.Fatalf("Got %d truncated exonerations, want 1", len(truncatedExonerations))
	}
	gotTruncated := truncatedExonerations[0].ExplanationHtml
	if len(gotTruncated) > MaxExplanationHTMLLength {
		t.Errorf("truncated ExplanationHtml length = %d, want <= %d", len(gotTruncated), MaxExplanationHTMLLength)
	}
	if !strings.HasSuffix(gotTruncated, "a...") {
		t.Errorf("truncated ExplanationHtml = %q, want suffix %q (no split &lt; entity)", gotTruncated[len(gotTruncated)-10:], "a...")
	}
}

func TestExoneratedTestDetail(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:           "foo_exonerated_target",
		Status:         runtests.TestExonerated,
		StartTime:      time.Now(),
		DurationMillis: 500,
	}

	result, exoneration, skipped, err := testDetailsToResultSink([]*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), outputRoot)
	if err != nil {
		t.Fatalf("Unexpected error mapping details: %v", err)
	}
	if skipped != "" {
		t.Errorf("Got skipped test %q, want empty", skipped)
	}
	if result == nil {
		t.Fatalf("Result is nil")
	}
	if exoneration == nil {
		t.Fatalf("Exoneration is nil")
	}

	// Verify that the exonerated target has its result mapped as FAILED
	if result.TestId != "foo_exonerated_target" {
		t.Errorf("Unexpected TestId: got %s", result.TestId)
	}
	if result.StatusV2 != resultpb.TestResult_FAILED {
		t.Errorf("Exonerated target status should be FAILED, got: %s", result.StatusV2)
	}

	// Verify the target's exoneration maps to the target's flat name
	if exoneration.TestId != "foo_exonerated_target" {
		t.Errorf("Exoneration maps to incorrect TestId: got %s", exoneration.TestId)
	}
	if exoneration.Reason != resultpb.ExonerationReason_OCCURS_ON_OTHER_CLS {
		t.Errorf("Unexpected Exoneration reason: got %v", exoneration.Reason)
	}
	if !strings.Contains(exoneration.ExplanationHtml, "foo_exonerated_target") {
		t.Errorf("ExplanationHtml does not name the test target: got %q", exoneration.ExplanationHtml)
	}

	// Custom ExonerationExplanation overrides the default and is HTML-escaped.
	detail.ExonerationExplanation = "Exonerated by LUCI Analysis (met failure_rate <threshold>)."
	_, customExoneration, _, err := testDetailsToResultSink([]*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), outputRoot)
	if err != nil {
		t.Fatalf("Unexpected error mapping details with custom explanation: %v", err)
	}
	wantTargetHTML := "Exonerated by LUCI Analysis (met failure_rate &lt;threshold&gt;)."
	if customExoneration.ExplanationHtml != wantTargetHTML {
		t.Errorf("custom target ExplanationHtml = %q, want %q", customExoneration.ExplanationHtml, wantTargetHTML)
	}
}

func TestExoneratedSummaryToResultSink(t *testing.T) {
	summary := &runtests.TestSummary{
		Tests: []runtests.TestDetails{
			{
				Name:      "test_exonerated_target",
				Status:    runtests.TestExonerated,
				StartTime: time.Now(),
			},
			{
				Name:      "test_exonerated_case",
				Status:    runtests.TestFailure,
				StartTime: time.Now(),
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{
							DisplayName: "test_exonerated_case/suite:case",
							SuiteName:   "suite",
							CaseName:    "case",
							Status:      runtests.TestExonerated,
						},
					},
				},
			},
			{
				Name:      "test_passed",
				Status:    runtests.TestSuccess,
				StartTime: time.Now(),
			},
		},
	}

	results, exonerations, skipped := SummaryToResultSink(summary, []*resultpb.StringPair{}, "")

	// test_exonerated_target reports 1 result (itself) and 1 target exoneration.
	// test_exonerated_case reports 2 results (the case and the target details) and 1 case exoneration.
	// test_passed reports 1 result (itself).
	// Total expected results: 1 (target) + 1 (case) + 1 (details of target) + 1 (passed target) = 4
	if len(results) != 4 {
		t.Errorf("Got %d results, want 4", len(results))
	}
	if len(exonerations) != 2 {
		t.Fatalf("Got %d exonerations, want 2", len(exonerations))
	}
	if len(skipped) != 0 {
		t.Errorf("Got skipped tests %v, want 0", skipped)
	}

	// Verify the two exonerations map to their respective targets
	exonerationIDs := []string{exonerations[0].TestId, exonerations[1].TestId}
	sort.Strings(exonerationIDs)

	expectedIDs := []string{"test_exonerated_case/suite:case", "test_exonerated_target"}
	if diff := cmp.Diff(exonerationIDs, expectedIDs); diff != "" {
		t.Errorf("Exoneration IDs differ (-got +want):\n%s", diff)
	}
}

func TestForEachSummaryTest(t *testing.T) {
	tests := []struct {
		name      string
		jsonInput string
		wantNames []string
		wantErr   bool
	}{
		{
			name:      "unknown fields before and after tests",
			jsonInput: `{"outputs":{"a":"b"},"tests":[{"name":"t1","result":"PASS"},{"name":"t2","result":"FAIL"}],"extra":[1,2,3]}`,
			wantNames: []string{"t1", "t2"},
		},
		{
			name:      "null tests followed by another key",
			jsonInput: `{"tests":null,"outputs":{"a":"b"}}`,
			wantNames: nil,
		},
		{
			name:      "empty tests array",
			jsonInput: `{"tests":[]}`,
			wantNames: nil,
		},
		{
			name:      "ignores failure_mode object alongside tests",
			jsonInput: `{"failure_mode":{"category":"infra","result":"FAIL","infra":{"domain":"tools"},"failures":[{"name":"task_state/BOT_DIED","result":"FAIL","category":"infra"}]},"tests":[{"name":"t1"},{"name":"t2"}],"outputs":{"a":"b"}}`,
			wantNames: []string{"t1", "t2"},
		},
		{
			name:      "top-level array instead of object",
			jsonInput: `[{"name":"t1"}]`,
			wantErr:   true,
		},
		{
			name:      "tests field is not an array",
			jsonInput: `{"tests":{"name":"t1"}}`,
			wantErr:   true,
		},
		{
			name:      "truncated JSON inside tests array",
			jsonInput: `{"tests":[{"name":"t1"`,
			wantErr:   true,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			summaryPath := filepath.Join(t.TempDir(), "summary.json")
			if err := os.WriteFile(summaryPath, []byte(tc.jsonInput), 0o600); err != nil {
				t.Fatalf("failed writing summary.json: %s", err)
			}
			var gotNames []string
			err := forEachSummaryTest(summaryPath, func(test *runtests.TestDetails) error {
				gotNames = append(gotNames, test.Name)
				return nil
			})
			if tc.wantErr {
				if err == nil {
					t.Errorf("forEachSummaryTest(%s) succeeded, want error", tc.jsonInput)
				}
				return
			}
			if err != nil {
				t.Fatalf("forEachSummaryTest(%s) failed: %s", tc.jsonInput, err)
			}
			if diff := cmp.Diff(tc.wantNames, gotNames); diff != "" {
				t.Errorf("test names differ (-want +got):\n%s", diff)
			}
		})
	}
}

func TestParseTestLocation(t *testing.T) {
	testCases := []struct {
		name  string
		label string
		want  *resultpb.TestLocation
	}{
		{
			name:  "standard GN label with target",
			label: "//src/sys/test_manager:test-manager-unittests",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/sys/test_manager",
			},
		},
		{
			name:  "GN label with toolchain",
			label: "//src/sys/test_manager:test-manager-unittests(//build/toolchain:x64)",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/sys/test_manager",
			},
		},
		{
			name:  "GN label with trailing slash in dir",
			label: "//src/sys/test_manager/:test-manager-unittests",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/sys/test_manager",
			},
		},
		{
			name:  "Bazel single at label",
			label: "@//src/sys/test_manager:test-manager-unittests",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/sys/test_manager",
			},
		},
		{
			name:  "Bazel double at label",
			label: "@@//src/sys/test_manager:test-manager-unittests",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/sys/test_manager",
			},
		},
		{
			name:  "Label with triple slashes",
			label: "///src:test",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src",
			},
		},
		{
			name:  "Label with triple slashes and file target",
			label: "///src/tests:test_runner.py",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/tests/test_runner.py",
			},
		},
		{
			name:  "Target with python script extension",
			label: "//src/tests:test_runner.py",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/tests/test_runner.py",
			},
		},
		{
			name:  "Target with cc extension",
			label: "//zircon/system/ulib/c/test:libc-test.cc",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//zircon/system/ulib/c/test/libc-test.cc",
			},
		},
		{
			name:  "Target with .cm component manifest",
			label: "//src/sys/test_manager:test-manager.cm",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/sys/test_manager",
			},
		},
		{
			name:  "Root package target",
			label: "//:tests",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//",
			},
		},
		{
			name:  "Root package target with file extension",
			label: "//:test.py",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//test.py",
			},
		},
		{
			name:  "Package directory only without colon",
			label: "//src/sys/test_manager",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/sys/test_manager",
			},
		},
		{
			name:  "Vendor google subsystem label",
			label: "//vendor/google/subsystem/tests:my_test",
			want: &resultpb.TestLocation{
				Repo:     VendorGoogleRepo,
				FileName: "//subsystem/tests",
			},
		},
		{
			name:  "Vendor google root target",
			label: "//vendor/google:my_test",
			want: &resultpb.TestLocation{
				Repo:     VendorGoogleRepo,
				FileName: "//",
			},
		},
		{
			name:  "Vendor google file target",
			label: "//vendor/google:test.py",
			want: &resultpb.TestLocation{
				Repo:     VendorGoogleRepo,
				FileName: "//test.py",
			},
		},
		{
			name:  "Vendor google nested file target",
			label: "//vendor/google/pkg:test.py",
			want: &resultpb.TestLocation{
				Repo:     VendorGoogleRepo,
				FileName: "//pkg/test.py",
			},
		},
		{
			name:  "Empty label",
			label: "",
			want:  nil,
		},
		{
			name:  "Whitespace label",
			label: "   ",
			want:  nil,
		},
		{
			name:  "Label with spaces",
			label: "some source label",
			want:  nil,
		},
		{
			name:  "Label without leading slashes",
			label: "src/sys:test",
			want:  nil,
		},
		{
			name:  "Path escaping root with ..",
			label: "//../../outside:test",
			want:  nil,
		},
		{
			name:  "Label with triple slashes escaping root with ..",
			label: "///../../outside:test",
			want:  nil,
		},
		{
			name:  "Toolchain missing closing parenthesis",
			label: "//src/sys:test(//build/toolchain:x64",
			want:  nil,
		},
		{
			name:  "Toolchain only without label",
			label: "(//build/toolchain:x64)",
			want:  nil,
		},
		{
			name:  "Unmatched closing parenthesis",
			label: "//src/sys:test)",
			want:  nil,
		},
		{
			name:  "Label with parentheses in path without toolchain",
			label: "//src/foo(bar):baz",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/foo(bar)",
			},
		},
		{
			name:  "Label with parentheses in path and toolchain",
			label: "//src/foo(bar):baz(//build/toolchain:x64)",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/foo(bar)",
			},
		},
		{
			name:  "Label with parentheses in directory path",
			label: "//src/foo(bar)/tests:my_test",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/foo(bar)/tests",
			},
		},
		{
			name:  "Toolchain with @// prefix",
			label: "//src/sys:test(@//build/toolchain:x64)",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/sys",
			},
		},
		{
			name:  "Toolchain with @@// prefix",
			label: "//src/sys:test(@@//build/toolchain:x64)",
			want: &resultpb.TestLocation{
				Repo:     DefaultRepo,
				FileName: "//src/sys",
			},
		},
		{
			name:  "Invalid toolchain ending in parenthesis",
			label: "//src/sys:test(invalid)",
			want:  nil,
		},
		{
			name:  "Filename exceeds max length",
			label: "//" + strings.Repeat("a/", MaxLocationFileNameLength/2+1) + ":my_test",
			want:  nil,
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := parseTestLocation(tc.label)
			if tc.want == nil {
				if err == nil {
					t.Errorf("parseTestLocation(%q) expected error, got nil", tc.label)
				}
			} else {
				if err != nil {
					t.Errorf("parseTestLocation(%q) unexpected error: %v", tc.label, err)
				}
				if !proto.Equal(got, tc.want) {
					t.Errorf("parseTestLocation(%q) = %+v, want %+v", tc.label, got, tc.want)
				}
			}
		})
	}
}

func TestSetTestMetadata_Location(t *testing.T) {
	t.Run("SourceLabel takes precedence", func(t *testing.T) {
		detail := runtests.TestDetails{
			SourceLabel: "//src/sys/foo:foo_test",
			GNLabel:     "//src/gn/bar:bar_test",
		}
		r := &sinkpb.TestResult{}
		setTestMetadata(r, &detail, "foo")
		if r.TestMetadata == nil || r.TestMetadata.Location == nil {
			t.Fatalf("expected Location to be populated")
		}
		want := &resultpb.TestLocation{
			Repo:     DefaultRepo,
			FileName: "//src/sys/foo",
		}
		if !proto.Equal(r.TestMetadata.Location, want) {
			t.Errorf("Location mismatch: got %+v, want %+v", r.TestMetadata.Location, want)
		}
	})

	t.Run("GNLabel is used as fallback when SourceLabel is empty", func(t *testing.T) {
		detail := runtests.TestDetails{
			GNLabel: "//src/gn/bar:bar_test(//build/toolchain:x64)",
		}
		r := &sinkpb.TestResult{}
		setTestMetadata(r, &detail, "bar")
		if r.TestMetadata == nil || r.TestMetadata.Location == nil {
			t.Fatalf("expected Location to be populated from GNLabel fallback")
		}
		want := &resultpb.TestLocation{
			Repo:     DefaultRepo,
			FileName: "//src/gn/bar",
		}
		if !proto.Equal(r.TestMetadata.Location, want) {
			t.Errorf("Location mismatch: got %+v, want %+v", r.TestMetadata.Location, want)
		}
	})

	t.Run("invalid label leaves location nil", func(t *testing.T) {
		detail := runtests.TestDetails{
			SourceLabel: "invalid label with spaces",
		}
		r := &sinkpb.TestResult{}
		setTestMetadata(r, &detail, "invalid")
		if r.TestMetadata == nil {
			t.Fatalf("expected TestMetadata to not be nil")
		}
		if r.TestMetadata.Location != nil {
			t.Errorf("expected Location to be nil, got %+v", r.TestMetadata.Location)
		}
	})
}

func TestTestDetailsToResultSink_Location(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:        "foo_test",
		SourceLabel: "//src/sys/foo:foo_test",
		Status:      runtests.TestSuccess,
		StartTime:   time.Now(),
	}
	result, _, _, err := testDetailsToResultSink([]*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), outputRoot)
	if err != nil {
		t.Fatalf("testDetailsToResultSink failed: %v", err)
	}
	if result.TestMetadata == nil || result.TestMetadata.Location == nil {
		t.Fatalf("expected TestMetadata.Location to be set")
	}
	want := &resultpb.TestLocation{
		Repo:     DefaultRepo,
		FileName: "//src/sys/foo",
	}
	if !proto.Equal(result.TestMetadata.Location, want) {
		t.Errorf("Location diff: got %+v, want %+v", result.TestMetadata.Location, want)
	}
}

func TestTestCaseToResultSink_Location(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:        "vendor_test",
		SourceLabel: "//vendor/google/tests:vendor_test",
		Status:      runtests.TestSuccess,
		StartTime:   time.Now(),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{
					DisplayName: "vendor_test/case_1",
					SuiteName:   "suite",
					CaseName:    "case_1",
					Status:      runtests.TestSuccess,
				},
			},
		},
	}
	results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(results) != 1 {
		t.Fatalf("expected 1 result, got %d", len(results))
	}
	res := results[0]
	if res.TestMetadata == nil || res.TestMetadata.Location == nil {
		t.Fatalf("expected TestMetadata.Location to be set")
	}
	want := &resultpb.TestLocation{
		Repo:     VendorGoogleRepo,
		FileName: "//tests",
	}
	if !proto.Equal(res.TestMetadata.Location, want) {
		t.Errorf("Location diff: got %+v, want %+v", res.TestMetadata.Location, want)
	}
}

func TestTestCaseToResultSink_StructuredTestID_TargetTest(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:      "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm",
		Status:    runtests.TestSuccess,
		StartTime: time.Now(),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{
					DisplayName: "FrobnicatedSuite.VerifyOutput",
					SuiteName:   "FrobnicatedSuite",
					CaseName:    "VerifyOutput",
					Status:      runtests.TestSuccess,
					Format:      "GoogleTest",
				},
			},
		},
	}
	results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(results) != 1 {
		t.Fatalf("expected 1 result, got %d", len(results))
	}
	res := results[0]
	if res.TestIdStructured == nil {
		t.Fatalf("expected TestIdStructured to be set")
	}
	want := &sinkpb.TestIdentifier{
		CoarseName:         "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm",
		FineName:           "FrobnicatedSuite",
		CaseNameComponents: []string{"VerifyOutput"},
	}
	if !proto.Equal(res.TestIdStructured, want) {
		t.Errorf("TestIdStructured diff: got %+v, want %+v", res.TestIdStructured, want)
	}
	if wantID := "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm/FrobnicatedSuite:VerifyOutput"; res.TestId != wantID {
		t.Errorf("TestId diff: got %q, want %q", res.TestId, wantID)
	}
}

// The legacy test_id keeps its pre-split form.
func TestTestCaseToResultSink_StructuredTestID_RunnerDerived(t *testing.T) {
	for _, tc := range []struct {
		runner         string
		caseName       string
		wantCoarseName string
		wantFineName   string
		wantCaseName   string
		wantScheme     string
		wantLegacyID   string
	}{
		{
			runner:         "gtest_runner",
			caseName:       "Inst/FrobnicatedSuite.VerifyOutput/0",
			wantCoarseName: "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm",
			wantFineName:   "Inst/FrobnicatedSuite",
			wantCaseName:   "VerifyOutput/0",
			wantScheme:     "gtest",
			wantLegacyID:   "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm/:Inst/FrobnicatedSuite.VerifyOutput/0",
		},
		{
			runner:         "rust_test_runner",
			caseName:       "tests::verify_output",
			wantCoarseName: "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm",
			wantFineName:   "tests",
			wantCaseName:   "verify_output",
			wantScheme:     "rust",
			wantLegacyID:   "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm/:tests::verify_output",
		},
		{
			runner:         "rust_test_runner",
			caseName:       "verify_output",
			wantCoarseName: "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm",
			wantFineName:   "crate",
			wantCaseName:   "verify_output",
			wantScheme:     "rust",
			wantLegacyID:   "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm/:verify_output",
		},
		{
			runner:         "elf_test_runner",
			caseName:       "main",
			wantCoarseName: "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm",
			wantFineName:   "undefined",
			wantCaseName:   "main",
			wantScheme:     "flat",
			wantLegacyID:   "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm/:main",
		},
	} {
		t.Run(tc.runner+"/"+tc.caseName, func(t *testing.T) {
			format, suiteNames, caseNames := runtests.CaseNamesForRunner(tc.runner, []string{tc.caseName})
			detail := &runtests.TestDetails{
				Name:      "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm",
				Status:    runtests.TestSuccess,
				StartTime: time.Now(),
				TestResult: runtests.TestResult{
					Runner: tc.runner,
					Cases: []runtests.TestCaseResult{
						{
							DisplayName: tc.caseName,
							SuiteName:   suiteNames[0],
							CaseName:    caseNames[0],
							Status:      runtests.TestSuccess,
							Format:      format,
						},
					},
				},
			}
			scheme := DetermineScheme(detail)
			if scheme != tc.wantScheme {
				t.Errorf("DetermineScheme() = %q, want %q", scheme, tc.wantScheme)
			}
			results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), scheme, t.TempDir())
			if len(results) != 1 {
				t.Fatalf("expected 1 result, got %d", len(results))
			}
			want := &sinkpb.TestIdentifier{
				CoarseName:         tc.wantCoarseName,
				FineName:           tc.wantFineName,
				CaseNameComponents: []string{tc.wantCaseName},
			}
			if !proto.Equal(results[0].TestIdStructured, want) {
				t.Errorf("TestIdStructured diff: got %+v, want %+v", results[0].TestIdStructured, want)
			}
			if results[0].TestId != tc.wantLegacyID {
				t.Errorf("TestId diff: got %q, want %q", results[0].TestId, tc.wantLegacyID)
			}
		})
	}
}

func TestTestCaseToResultSink_StructuredTestID_HostTest(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:      "host_x64/absl_hardening_tests",
		Status:    runtests.TestSuccess,
		StartTime: time.Now(),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{
					DisplayName: "AbseilHardeningTest.TestFeatureA",
					SuiteName:   "AbseilHardeningTest",
					CaseName:    "TestFeatureA",
					Status:      runtests.TestSuccess,
					Format:      "GoogleTest",
				},
			},
		},
	}
	results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(results) != 1 {
		t.Fatalf("expected 1 result, got %d", len(results))
	}
	res := results[0]
	if res.TestIdStructured == nil {
		t.Fatalf("expected TestIdStructured to be set")
	}
	want := &sinkpb.TestIdentifier{
		CoarseName:         "host_x64/absl_hardening_tests",
		FineName:           "AbseilHardeningTest",
		CaseNameComponents: []string{"TestFeatureA"},
	}
	if !proto.Equal(res.TestIdStructured, want) {
		t.Errorf("TestIdStructured diff: got %+v, want %+v", res.TestIdStructured, want)
	}
	if wantID := "host_x64/absl_hardening_tests/AbseilHardeningTest:TestFeatureA"; res.TestId != wantID {
		t.Errorf("TestId diff: got %q, want %q", res.TestId, wantID)
	}
}

func TestTestCaseToResultSink_StructuredTestID_RustEmptySuiteName(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:      "host_x64/structured_config_repackaging_test",
		Status:    runtests.TestSuccess,
		StartTime: time.Now(),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{
					DisplayName: "config_requires_values",
					SuiteName:   "",
					CaseName:    "config_requires_values",
					Status:      runtests.TestSuccess,
					Format:      "Rust",
				},
			},
		},
	}
	results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(results) != 1 {
		t.Fatalf("expected 1 result, got %d", len(results))
	}
	res := results[0]
	if res.TestIdStructured == nil {
		t.Fatalf("expected TestIdStructured to be set")
	}
	want := &sinkpb.TestIdentifier{
		CoarseName:         "host_x64/structured_config_repackaging_test",
		FineName:           "crate",
		CaseNameComponents: []string{"config_requires_values"},
	}
	if !proto.Equal(res.TestIdStructured, want) {
		t.Errorf("TestIdStructured diff: got %+v, want %+v", res.TestIdStructured, want)
	}
	if wantID := "host_x64/structured_config_repackaging_test/:config_requires_values"; res.TestId != wantID {
		t.Errorf("TestId diff: got %q, want %q", res.TestId, wantID)
	}
}

func TestGoPackageName(t *testing.T) {
	tests := []struct {
		name   string
		detail runtests.TestDetails
		want   string
	}{
		{
			name: "from source_label GN with toolchain",
			detail: runtests.TestDetails{
				SourceLabel: "//tools/testing/resultdb:resultdb_lib_tests(//build/toolchain:host_x64)",
			},
			want: "tools/testing/resultdb",
		},
		{
			name: "from gn_label without toolchain",
			detail: runtests.TestDetails{
				GNLabel: "//src/sys/pkg/lib/fuchsia-repo:tests",
			},
			want: "src/sys/pkg/lib/fuchsia-repo",
		},
		{
			name: "from source_label Bazel with @@// prefix",
			detail: runtests.TestDetails{
				SourceLabel: "@@//tools/go_test_parser:go_test_parser_lib_tests",
			},
			want: "tools/go_test_parser",
		},
		{
			name: "from source_label Bazel with @// prefix",
			detail: runtests.TestDetails{
				SourceLabel: "@//src/connectivity/network:tests",
			},
			want: "src/connectivity/network",
		},
		{
			name: "deeply nested directory path",
			detail: runtests.TestDetails{
				SourceLabel: "//src/developer/debug/shared:tests",
			},
			want: "src/developer/debug/shared",
		},
		{
			name: "root target falls back to Name",
			detail: runtests.TestDetails{
				Name:        "host_x64/root_target",
				SourceLabel: "//:root_target",
			},
			want: "host_x64/root_target",
		},
		{
			name: "missing labels falls back to host test Name without suffix stripping",
			detail: runtests.TestDetails{
				Name: "host_x64/resultdb_lib_tests",
			},
			want: "host_x64/resultdb_lib_tests",
		},
		{
			name: "missing labels falls back to fuchsia-pkg Name without URL parsing",
			detail: runtests.TestDetails{
				Name: "fuchsia-pkg://fuchsia.com/my-test-package#meta/my-test.cm",
			},
			want: "fuchsia-pkg://fuchsia.com/my-test-package#meta/my-test.cm",
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			detail := tc.detail
			detail.Status = runtests.TestSuccess
			detail.Cases = []runtests.TestCaseResult{
				{
					CaseName: "TestFoo",
					Format:   "Go",
					Status:   runtests.TestSuccess,
				},
			}
			results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, &detail, DetermineSubInvocationTarget(&detail), DetermineScheme(&detail), "")
			if len(results) == 0 || results[0].TestIdStructured == nil {
				t.Fatalf("expected structured test result")
			}
			if got := results[0].TestIdStructured.FineName; got != tc.want {
				t.Errorf("fine_name = %q, want %q", got, tc.want)
			}
		})
	}
}

func TestTestCaseToResultSink_StructuredTestID_Go(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:        "host_x64/resultdb_lib_tests",
		SourceLabel: "//tools/testing/resultdb:resultdb_lib_tests",
		Status:      runtests.TestSuccess,
		StartTime:   time.Now(),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{
					DisplayName: "TestTopLevel",
					SuiteName:   "",
					CaseName:    "TestTopLevel",
					Status:      runtests.TestSuccess,
					Format:      "Go",
				},
				{
					DisplayName: "TestParent/subtest_1",
					SuiteName:   "TestParent",
					CaseName:    "subtest_1",
					Status:      runtests.TestSuccess,
					Format:      "Go",
				},
				{
					DisplayName: "TestParent/subtest_2/nested",
					SuiteName:   "TestParent",
					CaseName:    "subtest_2/nested",
					Status:      runtests.TestSuccess,
					Format:      "Go",
				},
				{
					DisplayName: "TestSSHRmDir//some/dir",
					SuiteName:   "TestSSHRmDir",
					CaseName:    "/some/dir",
					Status:      runtests.TestSuccess,
					Format:      "Go",
				},
				{
					DisplayName: "TestParse/trailing/\\s+.../",
					SuiteName:   "TestParse",
					CaseName:    "trailing/\\s+.../",
					Status:      runtests.TestSuccess,
					Format:      "Go",
				},
				{
					DisplayName: " #1/!2",
					SuiteName:   "TestPunctuation",
					CaseName:    " #1/!2",
					Status:      runtests.TestSuccess,
					Format:      "Go",
				},
				{
					SuiteName: "TestFallback",
					CaseName:  "FallbackCase",
					Status:    runtests.TestSuccess,
					Format:    "Go",
				},
			},
		},
	}
	results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(results) != 7 {
		t.Fatalf("expected 7 results, got %d", len(results))
	}

	// 1. Top-level test: package fine_name, test function as single case component.
	want0 := &sinkpb.TestIdentifier{
		CoarseName:         "host_x64/resultdb_lib_tests",
		FineName:           "tools/testing/resultdb",
		CaseNameComponents: []string{"TestTopLevel"},
	}
	if !proto.Equal(results[0].TestIdStructured, want0) {
		t.Errorf("results[0].TestIdStructured diff: got %+v, want %+v", results[0].TestIdStructured, want0)
	}

	// 2. Subtest: package fine_name, full DisplayName as single case component without splitting.
	want1 := &sinkpb.TestIdentifier{
		CoarseName:         "host_x64/resultdb_lib_tests",
		FineName:           "tools/testing/resultdb",
		CaseNameComponents: []string{"TestParent/subtest_1"},
	}
	if !proto.Equal(results[1].TestIdStructured, want1) {
		t.Errorf("results[1].TestIdStructured diff: got %+v, want %+v", results[1].TestIdStructured, want1)
	}

	// 3. Nested subtest: package fine_name, full DisplayName preserved verbatim.
	want2 := &sinkpb.TestIdentifier{
		CoarseName:         "host_x64/resultdb_lib_tests",
		FineName:           "tools/testing/resultdb",
		CaseNameComponents: []string{"TestParent/subtest_2/nested"},
	}
	if !proto.Equal(results[2].TestIdStructured, want2) {
		t.Errorf("results[2].TestIdStructured diff: got %+v, want %+v", results[2].TestIdStructured, want2)
	}

	// 4. Leading / consecutive slashes in subtest name (e.g. t.Run("/some/dir")): slashes preserved verbatim.
	want3 := &sinkpb.TestIdentifier{
		CoarseName:         "host_x64/resultdb_lib_tests",
		FineName:           "tools/testing/resultdb",
		CaseNameComponents: []string{"TestSSHRmDir//some/dir"},
	}
	if !proto.Equal(results[3].TestIdStructured, want3) {
		t.Errorf("results[3].TestIdStructured diff: got %+v, want %+v", results[3].TestIdStructured, want3)
	}

	// 5. Trailing slash subtest (e.g. t.Run(".../\\s+.../")): slashes preserved verbatim.
	want4 := &sinkpb.TestIdentifier{
		CoarseName:         "host_x64/resultdb_lib_tests",
		FineName:           "tools/testing/resultdb",
		CaseNameComponents: []string{"TestParse/trailing/\\s+.../"},
	}
	if !proto.Equal(results[4].TestIdStructured, want4) {
		t.Errorf("results[4].TestIdStructured diff: got %+v, want %+v", results[4].TestIdStructured, want4)
	}

	// 6. Leading reserved character: reserved char <= ',' wrapped in brackets, slashes preserved verbatim.
	want5 := &sinkpb.TestIdentifier{
		CoarseName:         "host_x64/resultdb_lib_tests",
		FineName:           "tools/testing/resultdb",
		CaseNameComponents: []string{"[ #1/!2]"},
	}
	if !proto.Equal(results[5].TestIdStructured, want5) {
		t.Errorf("results[5].TestIdStructured diff: got %+v, want %+v", results[5].TestIdStructured, want5)
	}

	// 7. Fallback to CaseName when DisplayName is empty.
	want6 := &sinkpb.TestIdentifier{
		CoarseName:         "host_x64/resultdb_lib_tests",
		FineName:           "tools/testing/resultdb",
		CaseNameComponents: []string{"FallbackCase"},
	}
	if !proto.Equal(results[6].TestIdStructured, want6) {
		t.Errorf("results[6].TestIdStructured diff: got %+v, want %+v", results[6].TestIdStructured, want6)
	}
}

func TestTestCaseToResultSink_StructuredTestID_Exoneration(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:      "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm",
		Status:    runtests.TestFailure,
		StartTime: time.Now(),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{
					DisplayName: "Suite.ExoneratedCase",
					SuiteName:   "Suite",
					CaseName:    "ExoneratedCase",
					Status:      runtests.TestExonerated,
					Format:      "GoogleTest",
				},
			},
		},
	}
	_, exonerations, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(exonerations) != 1 {
		t.Fatalf("expected 1 exoneration, got %d", len(exonerations))
	}
	exon := exonerations[0]
	if exon.TestIdStructured == nil {
		t.Fatalf("expected TestIdStructured to be set on exoneration")
	}
	want := &sinkpb.TestIdentifier{
		CoarseName:         "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm",
		FineName:           "Suite",
		CaseNameComponents: []string{"ExoneratedCase"},
	}
	if !proto.Equal(exon.TestIdStructured, want) {
		t.Errorf("Exoneration TestIdStructured diff: got %+v, want %+v", exon.TestIdStructured, want)
	}
	if wantID := "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm/Suite:ExoneratedCase"; exon.TestId != wantID {
		t.Errorf("Exoneration TestId diff: got %q, want %q", exon.TestId, wantID)
	}
}

func TestTestDetailsToResultSink_StructuredTestID(t *testing.T) {
	outputRoot := t.TempDir()

	t.Run("target test with product bundle suffix", func(t *testing.T) {
		detail := &runtests.TestDetails{
			Name:      "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm-core.x64",
			Status:    runtests.TestExonerated,
			StartTime: time.Now(),
		}
		res, exon, _, err := testDetailsToResultSink([]*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), outputRoot)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		want := &sinkpb.TestIdentifier{
			CaseNameComponents: []string{"fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm"},
		}
		if !proto.Equal(res.TestIdStructured, want) {
			t.Errorf("TestIdStructured diff: got %+v, want %+v", res.TestIdStructured, want)
		}
		if res.TestId != detail.Name {
			t.Errorf("TestId = %q, want %q", res.TestId, detail.Name)
		}
		if exon == nil || exon.TestIdStructured == nil {
			t.Fatalf("expected exoneration with TestIdStructured")
		}
		if !proto.Equal(exon.TestIdStructured, want) {
			t.Errorf("Exoneration TestIdStructured diff: got %+v, want %+v", exon.TestIdStructured, want)
		}
	})

	t.Run("host test", func(t *testing.T) {
		detail := &runtests.TestDetails{
			Name:      "host_x64/standalone_tool_test",
			Status:    runtests.TestSuccess,
			StartTime: time.Now(),
		}
		res, _, _, err := testDetailsToResultSink([]*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), outputRoot)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		want := &sinkpb.TestIdentifier{
			CaseNameComponents: []string{"host_x64/standalone_tool_test"},
		}
		if !proto.Equal(res.TestIdStructured, want) {
			t.Errorf("TestIdStructured diff: got %+v, want %+v", res.TestIdStructured, want)
		}
	})

	t.Run("test with cases has nil TestIdStructured", func(t *testing.T) {
		detail := &runtests.TestDetails{
			Name:      "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm",
			Status:    runtests.TestSuccess,
			StartTime: time.Now(),
			TestResult: runtests.TestResult{
				Cases: []runtests.TestCaseResult{
					{
						SuiteName: "Suite",
						CaseName:  "Case",
						Status:    runtests.TestSuccess,
					},
				},
			},
		}
		res, _, _, err := testDetailsToResultSink([]*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), outputRoot)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if res.TestId != detail.Name {
			t.Errorf("TestId diff: got %q, want %q", res.TestId, detail.Name)
		}
		if res.TestIdStructured != nil {
			t.Errorf("expected TestIdStructured to be nil when cases exist, got: %+v", res.TestIdStructured)
		}
	})

	t.Run("caseless skipped test has nil TestIdStructured", func(t *testing.T) {
		detail := &runtests.TestDetails{
			Name:      "fuchsia-pkg://fuchsia.com/my-package#meta/my-test.cm",
			Status:    runtests.TestSkipped,
			StartTime: time.Now(),
		}
		res, _, _, err := testDetailsToResultSink([]*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), outputRoot)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if res.TestId != detail.Name {
			t.Errorf("TestId diff: got %q, want %q", res.TestId, detail.Name)
		}
		if res.TestIdStructured != nil {
			t.Errorf("expected TestIdStructured to be nil for caseless skipped test, got: %+v", res.TestIdStructured)
		}
	})
}

func TestTestCaseToResultSink_StructuredTestID_LeadingDisallowedChars(t *testing.T) {
	outputRoot := t.TempDir()

	const pkgName = "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-test.cm"
	testCases := []struct {
		name         string
		suiteName    string
		caseName     string
		wantCoarse   string
		wantFine     string
		wantCase     string
		wantLegacyID string
	}{
		{
			name:         "component URL fragment case name starting with hash",
			suiteName:    "",
			caseName:     "#meta/test.cm",
			wantCoarse:   pkgName,
			wantFine:     "undefined",
			wantCase:     "[#meta/test.cm]",
			wantLegacyID: "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-test.cm/:#meta/test.cm",
		},
		{
			name:         "quoted case name starting with double quote",
			suiteName:    "TestParseValues",
			caseName:     "\"hello\"",
			wantCoarse:   pkgName,
			wantFine:     "TestParseValues",
			wantCase:     "[\"hello\"]",
			wantLegacyID: "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-test.cm/TestParseValues:\"hello\"",
		},
		{
			name:         "case name with multiple leading disallowed characters and spaces",
			suiteName:    "my-suite",
			caseName:     "   #!test_case",
			wantCoarse:   pkgName,
			wantFine:     "my-suite",
			wantCase:     "[   #!test_case]",
			wantLegacyID: "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-test.cm/my-suite:   #!test_case",
		},
		{
			name:         "leading asterisk is wrapped in brackets",
			suiteName:    "MySuite",
			caseName:     "*fixture",
			wantCoarse:   pkgName,
			wantFine:     "MySuite",
			wantCase:     "[*fixture]",
			wantLegacyID: "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-test.cm/MySuite:*fixture",
		},
		{
			name:         "regular case name without disallowed prefix is unchanged",
			suiteName:    "MySuite",
			caseName:     "MyCase",
			wantCoarse:   pkgName,
			wantFine:     "MySuite",
			wantCase:     "MyCase",
			wantLegacyID: "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-test.cm/MySuite:MyCase",
		},
		{
			name:         "empty case name produces empty case component",
			suiteName:    "MySuite",
			caseName:     "",
			wantCoarse:   pkgName,
			wantFine:     "MySuite",
			wantCase:     "",
			wantLegacyID: "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-test.cm/MySuite:",
		},
		{
			name:         "case name starting with hash is wrapped in brackets",
			suiteName:    "MySuite",
			caseName:     "###",
			wantCoarse:   pkgName,
			wantFine:     "MySuite",
			wantCase:     "[###]",
			wantLegacyID: "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-test.cm/MySuite:###",
		},
		{
			name:         "case name with single double quote is wrapped in brackets",
			suiteName:    "TestFailsParseValues",
			caseName:     "\"",
			wantCoarse:   pkgName,
			wantFine:     "TestFailsParseValues",
			wantCase:     "[\"]",
			wantLegacyID: "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-test.cm/TestFailsParseValues:\"",
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			detail := &runtests.TestDetails{
				Name:      "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-test.cm",
				Status:    runtests.TestSuccess,
				StartTime: time.Now(),
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{
							SuiteName: tc.suiteName,
							CaseName:  tc.caseName,
							Status:    runtests.TestSuccess,
							Format:    "GoogleTest",
						},
					},
				},
			}
			results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
			if len(results) != 1 {
				t.Fatalf("expected 1 result, got %d", len(results))
			}
			res := results[0]
			if res.TestIdStructured == nil {
				t.Fatalf("expected TestIdStructured to be set")
			}
			want := &sinkpb.TestIdentifier{
				CoarseName:         tc.wantCoarse,
				FineName:           tc.wantFine,
				CaseNameComponents: []string{tc.wantCase},
			}
			if !proto.Equal(res.TestIdStructured, want) {
				t.Errorf("TestIdStructured diff: got %+v, want %+v", res.TestIdStructured, want)
			}
			if res.TestId != tc.wantLegacyID {
				t.Errorf("legacy TestId diff: got %q, want %q", res.TestId, tc.wantLegacyID)
			}
		})
	}
}

func TestTestCaseToResultSink_StructuredTestID_FlatScheme(t *testing.T) {
	outputRoot := t.TempDir()
	detail := &runtests.TestDetails{
		Name:      "//scripts/shac/tests:cml_test",
		Status:    runtests.TestSuccess,
		StartTime: time.Now(),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{
				{
					DisplayName: "test_cml_format",
					SuiteName:   ":shac",
					CaseName:    "test_cml_format",
					Status:      runtests.TestSuccess,
					Format:      "shac",
				},
				{
					DisplayName: "InlineDirTest.InlineDirPino",
					SuiteName:   "",
					CaseName:    "InlineDirTest.InlineDirPino",
					Status:      runtests.TestSuccess,
					Format:      "FTF",
				},
				{
					SuiteName: "some_suite",
					CaseName:  "some_case",
					Status:    runtests.TestSuccess,
					Format:    "flat",
				},
			},
		},
	}
	results, _, _ := testCaseToResultSink(detail.Cases, []*resultpb.StringPair{}, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), outputRoot)
	if len(results) != 3 {
		t.Fatalf("expected 3 results, got %d", len(results))
	}
	// Multi-case flat suites use coarse=testName and fine="undefined" under fuchsia bundling.
	want0 := &sinkpb.TestIdentifier{
		CoarseName:         "//scripts/shac/tests:cml_test",
		FineName:           "undefined",
		CaseNameComponents: []string{"test_cml_format"},
	}
	if !proto.Equal(results[0].TestIdStructured, want0) {
		t.Errorf("results[0].TestIdStructured diff: got %+v, want %+v", results[0].TestIdStructured, want0)
	}

	want1 := &sinkpb.TestIdentifier{
		CoarseName:         "//scripts/shac/tests:cml_test",
		FineName:           "undefined",
		CaseNameComponents: []string{"InlineDirTest.InlineDirPino"},
	}
	if !proto.Equal(results[1].TestIdStructured, want1) {
		t.Errorf("results[1].TestIdStructured diff: got %+v, want %+v", results[1].TestIdStructured, want1)
	}

	want2 := &sinkpb.TestIdentifier{
		CoarseName:         "//scripts/shac/tests:cml_test",
		FineName:           "undefined",
		CaseNameComponents: []string{"some_case"},
	}
	if !proto.Equal(results[2].TestIdStructured, want2) {
		t.Errorf("results[2].TestIdStructured diff: got %+v, want %+v", results[2].TestIdStructured, want2)
	}
}

func TestDetermineScheme(t *testing.T) {
	testCases := []struct {
		name       string
		detail     *runtests.TestDetails
		wantScheme string
	}{
		{
			name:       "empty cases defaults to single",
			detail:     &runtests.TestDetails{},
			wantScheme: "single",
		},
		{
			name: "cases present with empty format defaults to flat",
			detail: &runtests.TestDetails{
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{CaseName: "test_something"},
					},
				},
			},
			wantScheme: "flat",
		},
		{
			name: "googletest format maps to gtest",
			detail: &runtests.TestDetails{
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{{Format: "GoogleTest"}},
				},
			},
			wantScheme: "gtest",
		},
		{
			name: "gtest format maps to gtest",
			detail: &runtests.TestDetails{
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{{Format: "gtest"}},
				},
			},
			wantScheme: "gtest",
		},
		{
			name: "rust format maps to rust",
			detail: &runtests.TestDetails{
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{{Format: "Rust"}},
				},
			},
			wantScheme: "rust",
		},
		{
			name: "go format maps to go",
			detail: &runtests.TestDetails{
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{{Format: "Go"}},
				},
			},
			wantScheme: "go",
		},
		{
			name: "mobly format maps to mobly",
			detail: &runtests.TestDetails{
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{{Format: "Mobly"}},
				},
			},
			wantScheme: "mobly",
		},
		{
			name: "junit format maps to junit",
			detail: &runtests.TestDetails{
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{{Format: "JUnit"}},
				},
			},
			wantScheme: "junit",
		},
		{
			name: "ftf format maps to flat",
			detail: &runtests.TestDetails{
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{{Format: "FTF"}},
				},
			},
			wantScheme: "flat",
		},
		{
			name: "shac format maps to flat",
			detail: &runtests.TestDetails{
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{{Format: "shac"}},
				},
			},
			wantScheme: "flat",
		},
		{
			name: "unknown format defaults to flat",
			detail: &runtests.TestDetails{
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{{Format: "Unknown"}},
				},
			},
			wantScheme: "flat",
		},
		{
			name: "cases with conflicting formats falls back to flat",
			detail: &runtests.TestDetails{
				Name: "conflicting-test",
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{
						{Format: "FTF"},
						{Format: "GoogleTest"},
					},
				},
			},
			wantScheme: "flat",
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			got := DetermineScheme(tc.detail)
			if got != tc.wantScheme {
				t.Errorf("DetermineScheme() = %q, want %q", got, tc.wantScheme)
			}
		})
	}
}

func TestCasePropertyCacheWithTags(t *testing.T) {
	detail := &runtests.TestDetails{
		Name:        "fuchsia-pkg://fuchsia.com/my-pkg#meta/my_test.cm",
		GNLabel:     "//src/foo:my_test(//build/toolchain:x64)",
		SourceLabel: "//src/foo:my_test",
		Status:      runtests.TestSuccess,
		StartTime:   time.Now(),
		Metadata:    metadata.TestMetadata{Owners: []string{"alice@example.com"}},
	}
	// Exercise repeated (Format, Tags) hits, distinct formats, and cache-cap overflow.
	for i := 0; i < 20; i++ {
		format := "Rust"
		if i == 3 {
			format = "FTF"
		}
		detail.Cases = append(detail.Cases, runtests.TestCaseResult{
			DisplayName: fmt.Sprintf("suite/case_%d", i),
			SuiteName:   "suite",
			CaseName:    fmt.Sprintf("case_%d", i),
			Status:      runtests.TestSuccess,
			Format:      format,
			Tags: []build.TestTag{
				{Key: "test_outcome", Value: "PASSED"},
				{Key: "idx", Value: fmt.Sprintf("val_%d", i%10)},
			},
		})
	}
	buildTags := []*resultpb.StringPair{{Key: "builder", Value: "core.x64-release"}}

	results, _, _ := testCaseToResultSink(detail.Cases, buildTags, detail, DetermineSubInvocationTarget(detail), DetermineScheme(detail), t.TempDir())
	if len(results) != len(detail.Cases) {
		t.Fatalf("got %d results, want %d", len(results), len(detail.Cases))
	}
	sortTags := cmpopts.SortSlices(func(a, b *resultpb.StringPair) bool {
		if a.Key != b.Key {
			return a.Key < b.Key
		}
		return a.Value < b.Value
	})
	for i, tc := range detail.Cases {
		wantProps, wantTags := testCaseProperties(tc.Format, tc.Tags, detail, buildTags)
		if diff := cmp.Diff(wantProps, results[i].Properties, protocmp.Transform()); diff != "" {
			t.Errorf("case %d properties differ (-want +got):\n%s", i, diff)
		}
		if diff := cmp.Diff(wantTags, results[i].Tags, protocmp.Transform(), sortTags); diff != "" {
			t.Errorf("case %d tags differ (-want +got):\n%s", i, diff)
		}
	}
	if results[10].Properties != results[0].Properties {
		t.Errorf("case 10 should reuse cached Properties pointer from case 0")
	}
	if results[13].Properties == results[3].Properties {
		t.Errorf("case 13 (Rust) must not reuse cached Properties from case 3 (FTF)")
	}
	if results[18].Properties == results[8].Properties {
		t.Errorf("case 18 should not hit cache after maxCachedPropsEntries overflow at case 8")
	}
}

func TestResultDBStatus(t *testing.T) {
	testCases := []struct {
		status         runtests.TestStatus
		wantStatus     resultpb.TestResult_Status
		wantReasonKind resultpb.FailureReason_Kind
		wantErr        bool
	}{
		{runtests.TestSuccess, resultpb.TestResult_PASSED, resultpb.FailureReason_KIND_UNSPECIFIED, false},
		{runtests.TestFailure, resultpb.TestResult_FAILED, resultpb.FailureReason_ORDINARY, false},
		{runtests.TestSkipped, resultpb.TestResult_SKIPPED, resultpb.FailureReason_KIND_UNSPECIFIED, false},
		{runtests.TestAborted, resultpb.TestResult_FAILED, resultpb.FailureReason_TIMEOUT, false},
		{runtests.TestInfraFailure, resultpb.TestResult_FAILED, resultpb.FailureReason_CRASH, false},
		{runtests.TestExonerated, resultpb.TestResult_FAILED, resultpb.FailureReason_ORDINARY, false},
		{runtests.TestPrecluded, resultpb.TestResult_PRECLUDED, resultpb.FailureReason_KIND_UNSPECIFIED, false},
		{runtests.TestStatus("UNKNOWN"), resultpb.TestResult_STATUS_UNSPECIFIED, resultpb.FailureReason_KIND_UNSPECIFIED, true},
	}
	for _, tc := range testCases {
		t.Run(string(tc.status), func(t *testing.T) {
			gotStatus, gotReasonKind, err := resultDBStatus(tc.status)
			if (err != nil) != tc.wantErr {
				t.Fatalf("resultDBStatus(%q) err = %v, wantErr %v", tc.status, err, tc.wantErr)
			}
			if gotStatus != tc.wantStatus {
				t.Errorf("resultDBStatus(%q) status = %v, want %v", tc.status, gotStatus, tc.wantStatus)
			}
			if gotReasonKind != tc.wantReasonKind {
				t.Errorf("resultDBStatus(%q) reasonKind = %v, want %v", tc.status, gotReasonKind, tc.wantReasonKind)
			}
		})
	}
}

func TestPrecludedResults(t *testing.T) {
	const wantSummary = "<p>Precluded: not run due to a higher-level failure.</p>"
	testCases := []struct {
		name            string
		summary         *runtests.TestSummary
		wantTestID      string
		wantStatus      resultpb.TestResult_Status
		wantSummaryHTML string
	}{
		{
			name: "precluded test target",
			summary: &runtests.TestSummary{
				Tests: []runtests.TestDetails{
					{
						Name:   "fuchsia-pkg://fuchsia.com/my-test#meta/my-test.cm",
						Status: runtests.TestPrecluded,
					},
				},
			},
			wantTestID:      "fuchsia-pkg://fuchsia.com/my-test#meta/my-test.cm",
			wantStatus:      resultpb.TestResult_PRECLUDED,
			wantSummaryHTML: wantSummary,
		},
		{
			name: "precluded test case within passing suite preserves PRECLUDED status",
			summary: &runtests.TestSummary{
				Tests: []runtests.TestDetails{
					{
						Name:   "fuchsia-pkg://fuchsia.com/my-test#meta/my-test.cm",
						Status: runtests.TestSuccess,
						TestResult: runtests.TestResult{
							Cases: []runtests.TestCaseResult{
								{
									SuiteName: "MySuite",
									CaseName:  "TestPrecludedCase",
									Status:    runtests.TestPrecluded,
									Format:    "gtest",
								},
							},
						},
					},
				},
			},
			wantTestID:      "fuchsia-pkg://fuchsia.com/my-test#meta/my-test.cm/MySuite:TestPrecludedCase",
			wantStatus:      resultpb.TestResult_PRECLUDED,
			wantSummaryHTML: wantSummary,
		},
	}
	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			results, _, _ := SummaryToResultSink(tc.summary, nil, t.TempDir())
			for _, r := range results {
				if r.TestId == tc.wantTestID {
					if r.StatusV2 != tc.wantStatus {
						t.Errorf("result %q StatusV2 = %v, want %v", r.TestId, r.StatusV2, tc.wantStatus)
					}
					if r.SummaryHtml != tc.wantSummaryHTML {
						t.Errorf("result %q SummaryHtml = %q, want %q", r.TestId, r.SummaryHtml, tc.wantSummaryHTML)
					}
					return
				}
			}
			t.Fatalf("did not find result for %q in mapped results", tc.wantTestID)
		})
	}
}

func TestLegacyTestCaseIDForCase(t *testing.T) {
	testCase := &runtests.TestCaseResult{DisplayName: "Suite.Case", SuiteName: "Suite", CaseName: "Case"}
	for _, tc := range []struct {
		runner string
		want   string
	}{
		{"gtest_runner", "pkg.cm/:Suite.Case"},
		{"", "pkg.cm/Suite:Case"},
	} {
		detail := &runtests.TestDetails{Name: "pkg.cm", TestResult: runtests.TestResult{Runner: tc.runner}}
		if got := LegacyTestCaseIDForCase(detail, testCase); got != tc.want {
			t.Errorf("LegacyTestCaseIDForCase(runner=%q) = %q, want %q", tc.runner, got, tc.want)
		}
	}
}

func TestDetermineSubInvocationTarget(t *testing.T) {
	tests := []struct {
		name string
		test *runtests.TestDetails
		want SubInvocationTarget
	}{
		{
			name: "fuchsia-pkg caseless with product bundle suffix",
			test: &runtests.TestDetails{Name: "fuchsia-pkg://fuchsia.com/pkg#meta/test.cm-core.x64"},
			want: SubInvocationTarget{
				ModuleName:   "fuchsia-pkg/flat/core.x64",
				ModuleScheme: "flat",
			},
		},
		{
			name: "fuchsia-pkg caseless without pb",
			test: &runtests.TestDetails{Name: "fuchsia-pkg://custom.repo.example/pkg#meta/test.cm"},
			want: SubInvocationTarget{
				ModuleName:   "fuchsia-pkg/flat",
				ModuleScheme: "flat",
			},
		},
		{
			name: "boot path caseless",
			test: &runtests.TestDetails{Name: "/boot/test/foo"},
			want: SubInvocationTarget{
				ModuleName:   "boot/flat",
				ModuleScheme: "flat",
			},
		},
		{
			name: "double slash label with colon caseless",
			test: &runtests.TestDetails{Name: "//build:shac_test"},
			want: SubInvocationTarget{
				ModuleName:   "build/flat",
				ModuleScheme: "flat",
			},
		},
		{
			name: "bare caseless name omits segment",
			test: &runtests.TestDetails{Name: "core-tests-ticks.eng"},
			want: SubInvocationTarget{
				ModuleName:   "flat",
				ModuleScheme: "flat",
			},
		},
		{
			name: "multi-case FTF preserves casing and pb",
			test: &runtests.TestDetails{
				Name:       "fuchsia-pkg://fuchsia.com/pkg#meta/ftf.cm-core.x64",
				TestResult: runtests.TestResult{Cases: []runtests.TestCaseResult{{CaseName: "c", Format: "FTF"}}},
			},
			want: SubInvocationTarget{
				ModuleName:   "fuchsia-pkg/FTF/core.x64",
				ModuleScheme: bundledFuchsiaScheme,
			},
		},
		{
			name: "multi-case conflicting formats fall back to undefined",
			test: &runtests.TestDetails{
				Name: "fuchsia-pkg://fuchsia.com/pkg#meta/mixed.cm",
				TestResult: runtests.TestResult{Cases: []runtests.TestCaseResult{
					{CaseName: "c1", Format: "Rust"},
					{CaseName: "c2", Format: "Go"},
				}},
			},
			want: SubInvocationTarget{
				ModuleName:   "fuchsia-pkg/undefined",
				ModuleScheme: bundledFuchsiaScheme,
			},
		},
		{
			name: "multi-case FLAT format falls back to undefined",
			test: &runtests.TestDetails{
				Name:       "host_x64/multi_flat",
				TestResult: runtests.TestResult{Cases: []runtests.TestCaseResult{{CaseName: "C", Format: "FLAT"}}},
			},
			want: SubInvocationTarget{
				ModuleName:   "host_x64/undefined",
				ModuleScheme: bundledFuchsiaScheme,
			},
		},
		{
			name: "multi-case empty format falls back to undefined",
			test: &runtests.TestDetails{
				Name:       "core-tests.eng",
				TestResult: runtests.TestResult{Cases: []runtests.TestCaseResult{{CaseName: "C", Format: ""}}},
			},
			want: SubInvocationTarget{
				ModuleName:   "undefined",
				ModuleScheme: bundledFuchsiaScheme,
			},
		},
		{
			name: "multi-case case-insensitive match keeps first format casing",
			test: &runtests.TestDetails{
				Name: "host_x64/mobly",
				TestResult: runtests.TestResult{Cases: []runtests.TestCaseResult{
					{CaseName: "c0", Format: ""},
					{CaseName: "c1", Format: "Mobly"},
					{CaseName: "c2", Format: "mobly"},
				}},
			},
			want: SubInvocationTarget{
				ModuleName:   "host_x64/Mobly",
				ModuleScheme: bundledFuchsiaScheme,
			},
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := DetermineSubInvocationTarget(tc.test); got != tc.want {
				t.Errorf("DetermineSubInvocationTarget(%q) = %+v, want %+v", tc.test.Name, got, tc.want)
			}
		})
	}
}

func TestBundledStructuredIdentifiersAndLimits(t *testing.T) {
	hashSuffix := func(s string) string {
		sum := sha256.Sum256([]byte(s))
		return "_" + hex.EncodeToString(sum[:4])
	}

	caselessTarget := DetermineSubInvocationTarget(&runtests.TestDetails{Name: "!pkg/test.cm-core.x64"})
	gotCaseless, ok := BundledStructuredDetailCaseName(caselessTarget, &runtests.TestDetails{Name: "!pkg/test.cm-core.x64"})
	if !ok || gotCaseless != "[!pkg/test.cm]" {
		t.Errorf("BundledStructuredDetailCaseName = (%q, %v), want ([!pkg/test.cm], true)", gotCaseless, ok)
	}

	if gotTooLong, ok := BundledStructuredDetailCaseName(caselessTarget, &runtests.TestDetails{Name: strings.Repeat("a", MaxTestIDLength+1)}); ok || gotTooLong != "" {
		t.Errorf("BundledStructuredDetailCaseName(>512B) = (%q, %v), want (\"\", false)", gotTooLong, ok)
	}

	// Valid legacy ID under 512B whose sanitized/escaped structured caseless ID exceeds 512B gets hash-truncated.
	escapedDetail := &runtests.TestDetails{Name: "!" + strings.Repeat("x", 500)}
	escCase, ok := BundledStructuredDetailCaseName(DetermineSubInvocationTarget(escapedDetail), escapedDetail)
	if !ok || !strings.HasSuffix(escCase, hashSuffix("[!"+strings.Repeat("x", 500)+"]")) {
		t.Errorf("escaped caseless truncation = (%q, %v), want hash suffix", escCase, ok)
	}

	// Cased bundled fields: .cm-<pb> stripping, empty fine -> "undefined", UTF-8 SHA-256 truncation, level limits.
	longCase := "a" + strings.Repeat("é", 215)
	longDetail := &runtests.TestDetails{
		Name: "fuchsia-pkg://fuchsia.com/my-pkg#meta/my_test.cm-core.x64",
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{{CaseName: longCase, Format: "FTF"}},
		},
	}
	target := DetermineSubInvocationTarget(longDetail)
	coarse, fine, caseName, ok := BundledStructuredCaseFields(target, DetermineScheme(longDetail), longDetail, &longDetail.Cases[0])
	if !ok || coarse != "fuchsia-pkg://fuchsia.com/my-pkg#meta/my_test.cm" || fine != "undefined" || !strings.HasSuffix(caseName, hashSuffix(longCase)) || !utf8.ValidString(caseName) {
		t.Errorf("BundledStructuredCaseFields(long UTF-8) = (%q, %q, %q, %v)", coarse, fine, caseName, ok)
	}

	// Coarse > 300 bytes returns ok=false even when legacy ID <= 512 bytes.
	longCoarseDetail := &runtests.TestDetails{
		Name: "fuchsia-pkg://fuchsia.com/" + strings.Repeat("p", 290),
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{{SuiteName: "S", CaseName: "C", Format: "GoogleTest"}},
		},
	}
	if _, _, _, ok := BundledStructuredCaseFields(DetermineSubInvocationTarget(longCoarseDetail), "gtest", longCoarseDetail, &longCoarseDetail.Cases[0]); ok {
		t.Errorf("BundledStructuredCaseFields(>300B coarse) = ok=true, want false")
	}

	// Direct normalizeStructuredTestID edge cases: *fixture, multi-component cases, and tight overhead (prefixBudget < 0).
	fixtureTarget := SubInvocationTarget{ModuleName: "fuchsia-pkg/Rust", ModuleScheme: bundledFuchsiaScheme}
	if id, ok := normalizeStructuredTestID(fixtureTarget, &sinkpb.TestIdentifier{
		CoarseName:         "pkg",
		FineName:           "mod",
		CaseNameComponents: []string{FixtureCaseName},
	}, "legacy"); !ok || id.GetCaseNameComponents()[0] != FixtureCaseName {
		t.Errorf("in-limit *fixture normalizeStructuredTestID = (%+v, %v), want preserved", id, ok)
	}
	// Escaped delimiter bytes ('#', '!', ':', '\\') within the case name must fit <= 512 encoded bytes after truncation.
	escapedLongCase := strings.Repeat("a:", 220)
	if id, ok := normalizeStructuredTestID(fixtureTarget, &sinkpb.TestIdentifier{
		CoarseName:         "pkg",
		FineName:           "mod",
		CaseNameComponents: []string{escapedLongCase},
	}, "legacy"); !ok || !strings.HasSuffix(id.GetCaseNameComponents()[0], hashSuffix(escapedLongCase)) {
		t.Errorf("escaped delimiter case truncation = (%+v, %v), want hash suffix", id, ok)
	} else if gotLen := len(":!::#") + countEscapedBytes(fixtureTarget.ModuleName) + len(fixtureTarget.ModuleScheme) + countEscapedBytes(id.GetCoarseName()) + countEscapedBytes(id.GetFineName()) + countEscapedBytes(id.GetCaseNameComponents()[0]); gotLen > MaxTestIDLength {
		t.Errorf("truncated escaped case encoded length = %d, want <= %d", gotLen, MaxTestIDLength)
	}
	if _, ok := normalizeStructuredTestID(fixtureTarget, &sinkpb.TestIdentifier{
		CoarseName:         strings.Repeat("c", 260),
		FineName:           strings.Repeat("f", 240),
		CaseNameComponents: []string{FixtureCaseName},
	}, "legacy"); ok {
		t.Errorf("oversized *fixture should return ok=false rather than truncating")
	}
	if _, ok := normalizeStructuredTestID(fixtureTarget, &sinkpb.TestIdentifier{
		CoarseName:         "c",
		FineName:           "f",
		CaseNameComponents: []string{strings.Repeat("a", 260), strings.Repeat("b", 260)},
	}, "legacy"); ok {
		t.Errorf("multi-component over-limit case should return ok=false")
	}
	if _, ok := normalizeStructuredTestID(fixtureTarget, &sinkpb.TestIdentifier{
		CoarseName:         strings.Repeat("c", 250),
		FineName:           strings.Repeat("f", 255),
		CaseNameComponents: []string{"very_long_case_name"},
	}, "legacy"); ok {
		t.Errorf("overhead leaving prefixBudget < 0 should return ok=false")
	}
	// Exact escaped byte accounting across '#', '!', ':', '\'.
	if got := countEscapedBytes(`a#b!c:d\e`); got != 13 {
		t.Errorf("countEscapedBytes = %d, want 13", got)
	}
}

func TestSuiteArtifactName(t *testing.T) {
	testCases := []struct {
		name       string
		testName   string
		runIdx     int
		outputFile string
		want       string
	}{
		{
			name:       "non-fuchsia.com host",
			testName:   "fuchsia-pkg://other.host/short#meta/test.cm",
			runIdx:     0,
			outputFile: "suite.log",
			want:       "other.host/short_meta/test.cm/suite.log",
		},
		{
			name:       "host run 0",
			testName:   "host_x64/go_test",
			runIdx:     0,
			outputFile: "suite.log",
			want:       "host_x64/go_test/suite.log",
		},
		{
			name:       "host repeat run",
			testName:   "host_x64/go_test",
			runIdx:     1,
			outputFile: "suite.log",
			want:       "run_1/host_x64/go_test/suite.log",
		},
		{
			name:       "truncated long package and file",
			testName:   "fuchsia-pkg://fuchsia.com/" + strings.Repeat("p", 160) + "#meta/" + strings.Repeat("c", 160) + ".cm",
			runIdx:     0,
			outputFile: "/dir/" + strings.Repeat("f", 120) + ".log",
			want:       "fuchsia.com/" + strings.Repeat("p", 160) + "_meta/" + strings.Repeat("c", 69) + "_52f11802",
		},
		{
			name:       "truncated repeat run",
			testName:   "host_x64/go_test",
			runIdx:     2,
			outputFile: "/dir/" + strings.Repeat("f", 240) + ".log",
			want:       "run_2/host_x64/go_test/dir/" + strings.Repeat("f", 220) + "_6b0f95f9",
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			if got := suiteArtifactName(tc.testName, tc.runIdx, tc.outputFile); got != tc.want {
				t.Errorf("suiteArtifactName(%q, %d, %q) = %q (len=%d), want %q (len=%d)", tc.testName, tc.runIdx, tc.outputFile, got, len(got), tc.want, len(tc.want))
			}
		})
	}
}

type decodedUploads struct {
	results             []*sinkpb.TestResult
	exonerations        []*sinkpb.TestExoneration
	resultBatchSizes    []int
	exonBatchSizes      []int
	artifactKeysPerLine [][]string
	artifacts           map[string]*sinkpb.Artifact
}

func writeTestFile(t testing.TB, root, relPath, content string) string {
	t.Helper()
	fullPath := filepath.Join(root, relPath)
	if err := os.MkdirAll(filepath.Dir(fullPath), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(fullPath, []byte(content), 0o644); err != nil {
		t.Fatal(err)
	}
	return fullPath
}

func writeSummary(t testing.TB, dir, name string, tests []runtests.TestDetails) string {
	t.Helper()
	b, err := json.Marshal(runtests.TestSummary{Tests: tests})
	if err != nil {
		t.Fatal(err)
	}
	return writeTestFile(t, dir, name, string(b))
}

func suiteWithLog(name string, status runtests.TestStatus, suite, caseName, format string) runtests.TestDetails {
	return runtests.TestDetails{
		Name:   name,
		Status: status,
		TestResult: runtests.TestResult{
			OutputDir:   "suite_out",
			OutputFiles: []string{"suite.log"},
			Cases:       []runtests.TestCaseResult{{SuiteName: suite, CaseName: caseName, Status: status, Format: format}},
		},
	}
}

func readUploadRequests(t testing.TB, filePath string) []UploadRequest {
	t.Helper()
	f, err := os.Open(filePath)
	if err != nil {
		t.Fatalf("open %s: %v", filePath, err)
	}
	defer f.Close()
	var reqs []UploadRequest
	for dec := json.NewDecoder(f); dec.More(); {
		var req UploadRequest
		if err := dec.Decode(&req); err != nil {
			t.Fatalf("decode %s: %v", filePath, err)
		}
		reqs = append(reqs, req)
	}
	return reqs
}

func decodeUploadRequests(t testing.TB, reqs []UploadRequest) decodedUploads {
	t.Helper()
	out := decodedUploads{
		artifacts: make(map[string]*sinkpb.Artifact),
	}
	for _, req := range reqs {
		var lineKeys []string
		switch req.Endpoint {
		case "ReportTestResults":
			var r sinkpb.ReportTestResultsRequest
			if err := protojson.Unmarshal(req.Data, &r); err != nil {
				t.Fatal(err)
			}
			out.resultBatchSizes = append(out.resultBatchSizes, len(r.TestResults))
			out.results = append(out.results, r.TestResults...)
		case "ReportTestExonerations":
			var e sinkpb.ReportTestExonerationsRequest
			if err := protojson.Unmarshal(req.Data, &e); err != nil {
				t.Fatal(err)
			}
			out.exonBatchSizes = append(out.exonBatchSizes, len(e.TestExonerations))
			out.exonerations = append(out.exonerations, e.TestExonerations...)
		case "ReportInvocationLevelArtifacts":
			var invReq sinkpb.ReportInvocationLevelArtifactsRequest
			if err := protojson.Unmarshal(req.Data, &invReq); err != nil {
				t.Fatal(err)
			}
			for k, v := range invReq.Artifacts {
				lineKeys = append(lineKeys, k)
				out.artifacts[k] = v
			}
			sort.Strings(lineKeys)
		}
		out.artifactKeysPerLine = append(out.artifactKeysPerLine, lineKeys)
	}
	return out
}

func readArtifactKeysPerLine(t testing.TB, filePath string) [][]string {
	t.Helper()
	return decodeUploadRequests(t, readUploadRequests(t, filePath)).artifactKeysPerLine
}

func indexBatchesByTarget(batches []SubInvocationBatch) ([]SubInvocationTarget, map[SubInvocationTarget]string) {
	byTarget := make(map[SubInvocationTarget]string, len(batches))
	targets := make([]SubInvocationTarget, 0, len(batches))
	for _, b := range batches {
		byTarget[b.Target] = b.FilePath
		targets = append(targets, b.Target)
	}
	return targets, byTarget
}

func decodedTestIDs(results []*sinkpb.TestResult) []string {
	ids := make([]string, 0, len(results))
	for _, r := range results {
		ids = append(ids, r.TestId)
	}
	return ids
}

func TestTestToUploadRequests(t *testing.T) {
	suiteDetail := func(status runtests.TestStatus) *runtests.TestDetails {
		return &runtests.TestDetails{
			Name:      "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-test.cm",
			Status:    status,
			StartTime: time.Now(),
			TestResult: runtests.TestResult{
				OutputDir:   "my_output_dir",
				OutputFiles: []string{"stdout-and-stderr.txt"},
				Cases:       []runtests.TestCaseResult{{SuiteName: "MySuite", CaseName: "MyCase", Status: runtests.TestSuccess, Format: "Rust"}},
			},
		}
	}

	t.Run("passing suite artifact", func(t *testing.T) {
		outputRoot := t.TempDir()
		logFile := writeTestFile(t, outputRoot, filepath.Join("my_output_dir", "stdout-and-stderr.txt"), "log content")

		detail := suiteDetail(runtests.TestSuccess)
		reqs, skipped, err := testToUploadRequests(detail, nil, outputRoot, DetermineSubInvocationTarget(detail), 0)
		if err != nil || len(skipped) != 0 {
			t.Fatalf("testToUploadRequests(passing) = skipped:%v err:%v", skipped, err)
		}
		artifacts := decodeUploadRequests(t, reqs).artifacts
		if art, ok := artifacts["fuchsia.com/my-pkg_meta/my-test.cm/stdout-and-stderr.txt"]; !ok || art.GetFilePath() != logFile {
			t.Errorf("passing suite artifacts = %+v, want suite log %q", artifacts, logFile)
		}
	})

	t.Run("repeat failing suite artifact", func(t *testing.T) {
		outputRoot := t.TempDir()
		logFile := writeTestFile(t, outputRoot, filepath.Join("my_output_dir", "stdout-and-stderr.txt"), "log content")

		detail := suiteDetail(runtests.TestFailure)
		reqs, skipped, err := testToUploadRequests(detail, nil, outputRoot, DetermineSubInvocationTarget(detail), 1)
		if err != nil || len(skipped) != 0 {
			t.Fatalf("testToUploadRequests(failing) = skipped:%v err:%v", skipped, err)
		}
		artifacts := decodeUploadRequests(t, reqs).artifacts
		if art, ok := artifacts["run_1/fuchsia.com/my-pkg_meta/my-test.cm/stdout-and-stderr.txt"]; !ok || art.GetFilePath() != logFile {
			t.Errorf("repeat failing suite artifacts = %+v, want run_1/ suite log %q", artifacts, logFile)
		}
	})

	t.Run("oversized skipped test name", func(t *testing.T) {
		longName := strings.Repeat("a", MaxTestIDLength+1)
		detail := &runtests.TestDetails{Name: longName, Status: runtests.TestFailure}
		reqs, skipped, err := testToUploadRequests(detail, nil, t.TempDir(), DetermineSubInvocationTarget(detail), 0)
		if err != nil || len(reqs) != 0 || !cmp.Equal(skipped, []string{longName}) {
			t.Errorf("skipped long test got reqs=%d skipped=%v err=%v", len(reqs), skipped, err)
		}
	})

	t.Run("batches results and exonerations over MaxBatchSize", func(t *testing.T) {
		cases := make([]runtests.TestCaseResult, MaxBatchSize*2+10)
		for i := range cases {
			cases[i] = runtests.TestCaseResult{
				DisplayName: fmt.Sprintf("suite/case_%d", i),
				SuiteName:   "suite",
				CaseName:    fmt.Sprintf("case_%d", i),
				Status:      runtests.TestExonerated,
				Format:      "Rust",
			}
		}
		detail := &runtests.TestDetails{
			Name:       "host_x64/multiplied_test",
			Status:     runtests.TestFailure,
			StartTime:  time.Unix(1700000000, 0),
			TestResult: runtests.TestResult{Cases: cases},
		}
		reqs, skipped, err := testToUploadRequests(detail, nil, t.TempDir(), DetermineSubInvocationTarget(detail), 0)
		if err != nil || len(skipped) != 0 {
			t.Fatalf("batch testToUploadRequests = skipped:%v err:%v", skipped, err)
		}
		decoded := decodeUploadRequests(t, reqs)
		if diff := cmp.Diff(decoded.resultBatchSizes, []int{MaxBatchSize, MaxBatchSize, 10}); diff != "" {
			t.Errorf("result batch sizes diff (-got +want):\n%s", diff)
		}
		if diff := cmp.Diff(decoded.exonBatchSizes, []int{MaxBatchSize, MaxBatchSize, 10}); diff != "" {
			t.Errorf("exoneration batch sizes diff (-got +want):\n%s", diff)
		}
	})
}

func TestPartitionSummarySubInvocations(t *testing.T) {
	var (
		goTarget    = SubInvocationTarget{ModuleName: "host_x64/Go", ModuleScheme: bundledFuchsiaScheme}
		rustTarget  = SubInvocationTarget{ModuleName: "fuchsia-pkg/Rust", ModuleScheme: bundledFuchsiaScheme}
		gtestTarget = SubInvocationTarget{ModuleName: "fuchsia-pkg/GoogleTest", ModuleScheme: bundledFuchsiaScheme}
		flatTarget  = SubInvocationTarget{ModuleName: "host_x64/flat", ModuleScheme: "flat"}
	)

	t.Run("partitions interleaved targets and bulk-skipped parent batch", func(t *testing.T) {
		outputRoot := t.TempDir()
		writeTestFile(t, outputRoot, filepath.Join("suite_out", "suite.log"), "suite")

		s1 := writeSummary(t, outputRoot, "s1.json", []runtests.TestDetails{
			suiteWithLog("host_x64/go_suite", runtests.TestSuccess, "", "TestGo", "Go"),
			suiteWithLog("fuchsia-pkg://fuchsia.com/pkg-r#meta/r1.cm", runtests.TestSuccess, "ModA", "c1", "Rust"),
			suiteWithLog("fuchsia-pkg://fuchsia.com/gtest-ok#meta/ok.cm", runtests.TestSuccess, "Suite", "Ok", "GoogleTest"),
			{Name: "fuchsia-pkg://fuchsia.com/skipped#meta/sk.cm", Status: runtests.TestSkipped},
		})
		s2 := writeSummary(t, outputRoot, "s2.json", []runtests.TestDetails{
			suiteWithLog("host_x64/go_suite", runtests.TestFailure, "", "TestGo", "Go"),
			suiteWithLog("fuchsia-pkg://fuchsia.com/pkg-r#meta/r2.cm", runtests.TestInfraFailure, "ModB", "c2", "Rust"),
			{Name: "host_x64/single_pass", Status: runtests.TestSuccess},
			{Name: "host_x64/single_fail", Status: runtests.TestFailure},
		})

		t.Setenv("TMPDIR", t.TempDir())
		batches, hasOversized, err := PartitionSummarySubInvocations([]string{s1, s2}, nil, outputRoot, nil)
		if err != nil || hasOversized {
			t.Fatalf("PartitionSummarySubInvocations = hasOversized:%v err:%v", hasOversized, err)
		}

		targets, byTarget := indexBatchesByTarget(batches)
		wantTargets := []SubInvocationTarget{{}, gtestTarget, rustTarget, goTarget, flatTarget}
		if diff := cmp.Diff(targets, wantTargets); diff != "" {
			t.Fatalf("partitioned targets diff (-got +want):\n%s", diff)
		}

		bulkReqs := readUploadRequests(t, byTarget[SubInvocationTarget{}])
		if len(bulkReqs) != 1 || bulkReqs[0].Endpoint != "ReportTestResults" {
			t.Fatalf("bulkReqs = %+v, want single ReportTestResults line", bulkReqs)
		}
		bulk := decodeUploadRequests(t, bulkReqs)
		if diff := cmp.Diff(bulk.artifactKeysPerLine, [][]string{nil}); diff != "" {
			t.Errorf("bulk skipped artifact keys diff (-got +want):\n%s", diff)
		}
		if diff := cmp.Diff(decodedTestIDs(bulk.results), []string{"fuchsia-pkg://fuchsia.com/skipped#meta/sk.cm"}); diff != "" {
			t.Errorf("bulkTestIDs diff (-got +want):\n%s", diff)
		}

		wantTestIDs := map[SubInvocationTarget][]string{
			gtestTarget: {
				"fuchsia-pkg://fuchsia.com/gtest-ok#meta/ok.cm/Suite:Ok",
			},
			rustTarget: {
				"fuchsia-pkg://fuchsia.com/pkg-r#meta/r1.cm/ModA:c1",
				"fuchsia-pkg://fuchsia.com/pkg-r#meta/r2.cm/ModB:c2",
			},
			goTarget: {
				"host_x64/go_suite/:TestGo",
				"host_x64/go_suite/:TestGo",
			},
			flatTarget: {
				"host_x64/single_pass",
				"host_x64/single_fail",
			},
		}
		for target, want := range wantTestIDs {
			got := decodedTestIDs(decodeUploadRequests(t, readUploadRequests(t, byTarget[target])).results)
			if diff := cmp.Diff(got, want); diff != "" {
				t.Errorf("target %+v test IDs diff (-got +want):\n%s", target, diff)
			}
		}
	})

	t.Run("prefixes repeat suite run artifacts across summaries", func(t *testing.T) {
		outputRoot := t.TempDir()
		writeTestFile(t, outputRoot, filepath.Join("suite_out", "suite.log"), "suite")

		s1 := writeSummary(t, outputRoot, "s1.json", []runtests.TestDetails{
			suiteWithLog("host_x64/go_suite", runtests.TestSuccess, "", "TestGo", "Go"),
			suiteWithLog("fuchsia-pkg://fuchsia.com/pkg-r#meta/r1.cm", runtests.TestSuccess, "ModA", "c1", "Rust"),
		})
		s2 := writeSummary(t, outputRoot, "s2.json", []runtests.TestDetails{
			suiteWithLog("host_x64/go_suite", runtests.TestFailure, "", "TestGo", "Go"),
			suiteWithLog("fuchsia-pkg://fuchsia.com/pkg-r#meta/r2.cm", runtests.TestInfraFailure, "ModB", "c2", "Rust"),
			suiteWithLog("host_x64/go_suite", runtests.TestFailure, "", "TestGo", "Go"),
		})

		t.Setenv("TMPDIR", t.TempDir())
		batches, hasOversized, err := PartitionSummarySubInvocations([]string{s1, s2}, nil, outputRoot, nil)
		if err != nil || hasOversized {
			t.Fatalf("PartitionSummarySubInvocations = hasOversized:%v err:%v", hasOversized, err)
		}

		_, byTarget := indexBatchesByTarget(batches)
		if diff := cmp.Diff(readArtifactKeysPerLine(t, byTarget[goTarget]), [][]string{
			nil,
			{"host_x64/go_suite/suite.log"},
			nil,
			{"run_1/host_x64/go_suite/suite.log"},
			nil,
			{"run_2/host_x64/go_suite/suite.log"},
		}); diff != "" {
			t.Errorf("go_suite artifact keys diff (-got +want):\n%s", diff)
		}
		if diff := cmp.Diff(readArtifactKeysPerLine(t, byTarget[rustTarget]), [][]string{
			nil,
			{"fuchsia.com/pkg-r_meta/r1.cm/suite.log"},
			nil,
			{"fuchsia.com/pkg-r_meta/r2.cm/suite.log"},
		}); diff != "" {
			t.Errorf("rust artifact keys diff (-got +want):\n%s", diff)
		}
	})

	t.Run("attaches parent artifacts only to failing sub-invocations", func(t *testing.T) {
		outputRoot := t.TempDir()
		writeTestFile(t, outputRoot, "infra_and_test_std_and_klog.txt", "parent")
		writeTestFile(t, outputRoot, filepath.Join("suite_out", "suite.log"), "suite")

		abortTarget := SubInvocationTarget{ModuleName: "abort_dir/flat", ModuleScheme: "flat"}
		summary := writeSummary(t, outputRoot, "summary.json", []runtests.TestDetails{
			suiteWithLog("host_x64/go_suite", runtests.TestSuccess, "", "TestGo", "Go"),
			suiteWithLog("host_x64/go_suite", runtests.TestFailure, "", "TestGo", "Go"),
			suiteWithLog("fuchsia-pkg://fuchsia.com/pkg-r#meta/r1.cm", runtests.TestSuccess, "ModA", "c1", "Rust"),
			suiteWithLog("fuchsia-pkg://fuchsia.com/pkg-r#meta/r2.cm", runtests.TestInfraFailure, "ModB", "c2", "Rust"),
			{
				Name:   "fuchsia-pkg://fuchsia.com/pkg-r#meta/r3.cm",
				Status: runtests.TestInfraFailure,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{{SuiteName: "ModC", CaseName: "c3", Status: runtests.TestInfraFailure, Format: "Rust"}},
				},
			},
			suiteWithLog("fuchsia-pkg://fuchsia.com/gtest-ok#meta/ok.cm", runtests.TestSuccess, "Suite", "Ok", "GoogleTest"),
			{Name: "host_x64/single_pass", Status: runtests.TestSuccess},
			{Name: "host_x64/single_fail", Status: runtests.TestFailure},
			{Name: "abort_dir/single_abort", Status: runtests.TestAborted},
			{Name: "fuchsia-pkg://fuchsia.com/skipped#meta/sk.cm", Status: runtests.TestSkipped},
		})

		t.Setenv("TMPDIR", t.TempDir())
		batches, hasOversized, err := PartitionSummarySubInvocations(
			[]string{summary},
			nil,
			outputRoot,
			InvocationLevelArtifacts(outputRoot, []string{"infra_and_test_std_and_klog.txt"}),
		)
		if err != nil || hasOversized {
			t.Fatalf("PartitionSummarySubInvocations = hasOversized:%v err:%v", hasOversized, err)
		}

		_, byTarget := indexBatchesByTarget(batches)
		wantArtifacts := map[SubInvocationTarget][][]string{
			goTarget: {
				nil,
				{"host_x64/go_suite/suite.log"},
				nil,
				{"run_1/host_x64/go_suite/suite.log"},
				{"parent/infra_and_test_std_and_klog.txt"},
			},
			rustTarget: {
				nil,
				{"fuchsia.com/pkg-r_meta/r1.cm/suite.log"},
				nil,
				{"fuchsia.com/pkg-r_meta/r2.cm/suite.log"},
				nil,
				{"parent/infra_and_test_std_and_klog.txt"},
			},
			gtestTarget: {
				nil,
				{"fuchsia.com/gtest-ok_meta/ok.cm/suite.log"},
			},
			flatTarget: {
				nil,
				nil,
				{"parent/infra_and_test_std_and_klog.txt"},
			},
			abortTarget: {
				nil,
				{"parent/infra_and_test_std_and_klog.txt"},
			},
			{}: {
				nil,
			},
		}
		for target, want := range wantArtifacts {
			if diff := cmp.Diff(readArtifactKeysPerLine(t, byTarget[target]), want); diff != "" {
				t.Errorf("target %+v artifact keys diff (-got +want):\n%s", target, diff)
			}
		}
	})

	t.Run("disambiguates suffix and normalized prefix collisions", func(t *testing.T) {
		outputRoot := t.TempDir()
		writeTestFile(t, outputRoot, filepath.Join("suite_out", "suite.log"), "suite")

		summaryFile := writeSummary(t, outputRoot, "summary.json", []runtests.TestDetails{
			suiteWithLog("host_x64/foo", runtests.TestSuccess, "", "TestFoo1", "Go"),
			suiteWithLog("host_x64/foo", runtests.TestSuccess, "", "TestFoo2", "Go"),
			suiteWithLog("host_x64/foo_1", runtests.TestSuccess, "", "TestFooSibling", "Go"),
			suiteWithLog("host_x64/same:name", runtests.TestSuccess, "", "TestNorm1", "Go"),
			suiteWithLog("host_x64/same?name", runtests.TestSuccess, "", "TestNorm2", "Go"),
		})

		t.Setenv("TMPDIR", t.TempDir())
		batches, hasOversized, err := PartitionSummarySubInvocations(
			[]string{summaryFile},
			nil,
			outputRoot,
			nil,
		)
		if err != nil || hasOversized || len(batches) != 1 {
			t.Fatalf("PartitionSummarySubInvocations = batches:%v hasOversized:%v err:%v", batches, hasOversized, err)
		}
		if diff := cmp.Diff(readArtifactKeysPerLine(t, batches[0].FilePath), [][]string{
			nil,
			{"host_x64/foo/suite.log"},
			nil,
			{"run_1/host_x64/foo/suite.log"},
			nil,
			{"host_x64/foo_1/suite.log"},
			nil,
			{"host_x64/same_name/suite.log"},
			nil,
			{"run_1/host_x64/same_name/suite.log"},
		}); diff != "" {
			t.Errorf("collision artifact keys diff (-got +want):\n%s", diff)
		}
	})

	t.Run("bulk skipped batching and oversized skip names", func(t *testing.T) {
		tests := make([]runtests.TestDetails, 0, MaxBatchSize+8)
		wantBulkIDs := make([]string, 0, MaxBatchSize+5)
		for i := 0; i < MaxBatchSize+5; i++ {
			name := fmt.Sprintf("fuchsia-pkg://fuchsia.com/pkg#meta/skipped_%d.cm", i)
			tests = append(tests, runtests.TestDetails{Name: name, Status: runtests.TestSkipped})
			wantBulkIDs = append(wantBulkIDs, name)
		}
		longSkippedName := strings.Repeat("s", MaxTestIDLength+1)
		tests = append(tests,
			runtests.TestDetails{Name: longSkippedName, Status: runtests.TestSkipped},
			runtests.TestDetails{Name: "host_x64/exec_caseless", Status: runtests.TestSuccess},
			runtests.TestDetails{
				Name:   "fuchsia-pkg://fuchsia.com/my-pkg#meta/skipped-with-cases.cm",
				Status: runtests.TestSkipped,
				TestResult: runtests.TestResult{
					Cases: []runtests.TestCaseResult{{CaseName: "CaseSkipped", Status: runtests.TestSkipped, Format: "flat"}},
				},
			},
		)
		summaryFile := writeSummary(t, t.TempDir(), "summary.json", tests)

		t.Setenv("TMPDIR", t.TempDir())
		batches, hasOversized, err := PartitionSummarySubInvocations(
			[]string{summaryFile},
			nil,
			t.TempDir(),
			nil,
		)
		if err != nil {
			t.Fatalf("PartitionSummarySubInvocations failed: %v", err)
		}
		if !hasOversized {
			t.Errorf("hasOversized = false, want true")
		}
		targets, byTarget := indexBatchesByTarget(batches)
		wantTargets := []SubInvocationTarget{
			{},
			{ModuleName: "fuchsia-pkg/undefined", ModuleScheme: bundledFuchsiaScheme},
			flatTarget,
		}
		if diff := cmp.Diff(targets, wantTargets); diff != "" {
			t.Fatalf("targets diff (-got +want):\n%s", diff)
		}

		bulkReqs := readUploadRequests(t, byTarget[SubInvocationTarget{}])
		for _, req := range bulkReqs {
			if req.Endpoint != "ReportTestResults" {
				t.Errorf("endpoint = %q, want ReportTestResults", req.Endpoint)
			}
		}
		bulk := decodeUploadRequests(t, bulkReqs)
		for _, tr := range bulk.results {
			if tr.TestIdStructured != nil {
				t.Errorf("bulk skipped test %q TestIdStructured = %v, want nil", tr.TestId, tr.TestIdStructured)
			}
			if tr.StatusV2 != resultpb.TestResult_SKIPPED {
				t.Errorf("bulk skipped test %q StatusV2 = %v, want SKIPPED", tr.TestId, tr.StatusV2)
			}
		}
		if diff := cmp.Diff(bulk.resultBatchSizes, []int{MaxBatchSize, 5}); diff != "" {
			t.Errorf("bulkBatchSizes diff (-got +want):\n%s", diff)
		}
		if diff := cmp.Diff(decodedTestIDs(bulk.results), wantBulkIDs); diff != "" {
			t.Errorf("gotBulkIDs diff (-got +want):\n%s", diff)
		}
	})

	t.Run("cleans up temp files on error", func(t *testing.T) {
		tmpDir := t.TempDir()
		t.Setenv("TMPDIR", tmpDir)
		outputRoot := t.TempDir()
		goodSummary := writeSummary(t, outputRoot, "good.json", []runtests.TestDetails{
			{Name: "host_x64/fail", Status: runtests.TestFailure},
			{Name: "fuchsia-pkg://fuchsia.com/skipped#meta/sk.cm", Status: runtests.TestSkipped},
		})
		badSummary := writeTestFile(t, outputRoot, "bad.json", "{not json")

		// Mid-scan summary error after creating a batch temp file.
		batches, hasOversized, err := PartitionSummarySubInvocations(
			[]string{goodSummary, badSummary},
			nil,
			outputRoot,
			nil,
		)
		if err == nil || batches != nil || hasOversized {
			t.Fatalf("got batches=%v hasOversized=%v err=%v, want nil, false, non-nil error", batches, hasOversized, err)
		}
		entries, err := os.ReadDir(tmpDir)
		if err != nil {
			t.Fatal(err)
		}
		if len(entries) != 0 {
			t.Errorf("expected empty temp dir after summary error, got %d entries", len(entries))
		}
	})
}

func TestBundledStructuredTestIDLengthLimit_Exonerations(t *testing.T) {
	hashSuffix := func(s string) string {
		sum := sha256.Sum256([]byte(s))
		return "_" + hex.EncodeToString(sum[:4])
	}
	encodedStructuredLen := func(target SubInvocationTarget, id *sinkpb.TestIdentifier) int {
		n := len(":!::#") +
			countEscapedBytes(target.ModuleName) +
			len(target.ModuleScheme) +
			countEscapedBytes(id.GetCoarseName()) +
			countEscapedBytes(id.GetFineName())
		for i, c := range id.GetCaseNameComponents() {
			if i > 0 {
				n++
			}
			n += countEscapedBytes(c)
		}
		return n
	}

	rawCase := strings.Repeat("x", 420)
	caseDetail := &runtests.TestDetails{
		Name:   "fuchsia-pkg://fuchsia.com/my-package#meta/my-component-test.cm-core.x64",
		Status: runtests.TestFailure,
		TestResult: runtests.TestResult{
			Cases: []runtests.TestCaseResult{{
				SuiteName: "suite",
				CaseName:  rawCase,
				Status:    runtests.TestExonerated,
				Format:    "Rust",
			}},
		},
	}
	caseTarget := DetermineSubInvocationTarget(caseDetail)
	res, exon, skipped := testCaseToResultSink(caseDetail.Cases, nil, caseDetail, caseTarget, DetermineScheme(caseDetail), t.TempDir())
	if len(skipped) != 0 || len(res) != 1 || len(exon) != 1 {
		t.Fatalf("cased truncated exoneration got res=%d exon=%d skipped=%v", len(res), len(exon), skipped)
	}
	gotCase := res[0].TestIdStructured.GetCaseNameComponents()[0]
	if gotCase == rawCase || !strings.HasSuffix(gotCase, hashSuffix(rawCase)) || len(res[0].TestIdStructured.GetCoarseName()) > maxStructuredLevelLength || encodedStructuredLen(caseTarget, res[0].TestIdStructured) > MaxTestIDLength {
		t.Errorf("cased case name was not hash-truncated within limits: got=%q (encoded=%d)", gotCase, encodedStructuredLen(caseTarget, res[0].TestIdStructured))
	}
	if !proto.Equal(res[0].TestIdStructured, exon[0].TestIdStructured) || res[0].TestId != exon[0].TestId {
		t.Errorf("cased result/exoneration mismatch: res=%+v exon=%+v", res[0], exon[0])
	}

	caselessBase := "fuchsia-pkg://fuchsia.com/" + strings.Repeat("s", 460) + "#meta/t.cm"
	caselessDetail := &runtests.TestDetails{
		Name:   caselessBase + "-core.x64",
		Status: runtests.TestExonerated,
	}
	caselessTarget := DetermineSubInvocationTarget(caselessDetail)
	cRes, cExon, skippedID, err := testDetailsToResultSink(nil, caselessDetail, caselessTarget, t.TempDir())
	if err != nil || skippedID != "" {
		t.Fatalf("caseless truncated exoneration got skipped=%q err=%v", skippedID, err)
	}
	gotCaseless := cRes.TestIdStructured.GetCaseNameComponents()[0]
	if gotCaseless == caselessBase || !strings.HasSuffix(gotCaseless, hashSuffix(caselessBase)) || encodedStructuredLen(caselessTarget, cRes.TestIdStructured) > MaxTestIDLength {
		t.Errorf("caseless case name was not hash-truncated within limits: got=%q (encoded=%d)", gotCaseless, encodedStructuredLen(caselessTarget, cRes.TestIdStructured))
	}
	if !proto.Equal(cRes.TestIdStructured, cExon.TestIdStructured) || cRes.TestId != caselessDetail.Name || cExon.TestId != caselessDetail.Name {
		t.Errorf("caseless result/exoneration mismatch: res=%+v exon=%+v", cRes, cExon)
	}
}
