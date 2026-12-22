// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package testrunner

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/google/go-cmp/cmp"
	"github.com/google/go-cmp/cmp/cmpopts"

	"go.fuchsia.dev/fuchsia/tools/botanist"
	botanistconstants "go.fuchsia.dev/fuchsia/tools/botanist/constants"
	"go.fuchsia.dev/fuchsia/tools/botanist/targets"
	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/integration/testsharder"
	"go.fuchsia.dev/fuchsia/tools/lib/clock"
	"go.fuchsia.dev/fuchsia/tools/lib/color"
	"go.fuchsia.dev/fuchsia/tools/lib/ffxutil"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
	"go.fuchsia.dev/fuchsia/tools/lib/retry"
	"go.fuchsia.dev/fuchsia/tools/lib/streams"
	"go.fuchsia.dev/fuchsia/tools/lib/subprocess"
	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
	"go.fuchsia.dev/fuchsia/tools/testing/tap"
	"go.fuchsia.dev/fuchsia/tools/testing/testrunner/constants"
)

const (
	testFunc        = "Test"
	copySinksFunc   = "EnsureSinks"
	runSnapshotFunc = "RunSnapshot"
	closeFunc       = "Close"
)

type fakeTester struct {
	runTest     func(context.Context, testsharder.Test, io.Writer, io.Writer, string) (*runtests.TestDetails, error)
	reconnect   func(context.Context, testsharder.Test) error
	setupTest   func(context.Context, testsharder.Test) error
	funcCalls   []string
	outDirs     map[string]bool
	lastTestRun testsharder.Test
}

func testResult(test testsharder.Test, result runtests.TestStatus) *runtests.TestDetails {
	return &runtests.TestDetails{
		Name:    test.Name,
		GNLabel: test.Label,
		Status:  result,
	}
}

func (t *fakeTester) SetupTest(ctx context.Context, test testsharder.Test) error {
	if t.setupTest != nil {
		return t.setupTest(ctx, test)
	}
	return nil
}

func (t *fakeTester) Test(ctx context.Context, test testsharder.Test, stdout, stderr io.Writer, outDir string) (*runtests.TestDetails, error) {
	t.funcCalls = append(t.funcCalls, testFunc)
	if t.outDirs == nil {
		t.outDirs = make(map[string]bool)
	}
	t.outDirs[outDir] = true
	result := runtests.TestSuccess
	t.lastTestRun = test
	if t.runTest != nil {
		return t.runTest(ctx, test, stdout, stderr, outDir)
	}

	return testResult(test, result), nil
}

func (t *fakeTester) ProcessResult(ctx context.Context, test testsharder.Test, outDir string, testResult *runtests.TestDetails, err error) (*runtests.TestDetails, error) {
	return testResult, err
}

func (t *fakeTester) Close() error {
	t.funcCalls = append(t.funcCalls, closeFunc)
	return nil
}

func (t *fakeTester) EnsureSinks(_ context.Context, _ []runtests.DataSinkMap, _ *TestOutputs) error {
	t.funcCalls = append(t.funcCalls, copySinksFunc)
	return nil
}

func (t *fakeTester) RunSnapshot(_ context.Context, _ string) error {
	t.funcCalls = append(t.funcCalls, runSnapshotFunc)
	return nil
}

func (t *fakeTester) Reconnect(ctx context.Context) error {
	if t.reconnect != nil {
		return t.reconnect(ctx, t.lastTestRun)
	}
	return nil
}

func TestValidateTest(t *testing.T) {
	cases := []struct {
		name      string
		test      testsharder.Test
		expectErr bool
	}{
		{
			name: "missing name",
			test: testsharder.Test{
				Test: build.Test{
					OS:   "linux",
					Path: "/foo/bar",
				},
				Runs: 1,
			},
			expectErr: true,
		},
		{
			name: "missing OS",
			test: testsharder.Test{
				Test: build.Test{
					Name: "test1",
					Path: "/foo/bar",
				},
				Runs: 1,
			},
			expectErr: true,
		},
		{
			name: "spurious package URL",
			test: testsharder.Test{
				Test: build.Test{
					Name:       "test1",
					OS:         "linux",
					PackageURL: "fuchsia-pkg://test1",
				},
				Runs: 1,
			},
			expectErr: true,
		},
		{
			name: "missing required path",
			test: testsharder.Test{
				Test: build.Test{
					Name: "test1",
					OS:   "linux",
				},
				Runs: 1,
			},
			expectErr: true,
		},
		{
			name: "missing required package_url or path",
			test: testsharder.Test{
				Test: build.Test{
					Name: "test1",
					OS:   "fuchsia",
				},
				Runs: 1,
			},
			expectErr: true,
		},
		{
			name: "missing runs",
			test: testsharder.Test{
				Test: build.Test{
					Name: "test1",
					OS:   "linux",
					Path: "/foo/bar",
				},
			},
			expectErr: true,
		},
		{
			name: "missing run algorithm",
			test: testsharder.Test{
				Test: build.Test{
					Name: "test1",
					OS:   "linux",
					Path: "/foo/bar",
				},
				Runs: 2,
			},
			expectErr: true,
		},
		{
			name: "valid test with path",
			test: testsharder.Test{
				Test: build.Test{
					Name: "test1",
					OS:   "linux",
					Path: "/foo/bar",
				},
				Runs: 1,
			},
			expectErr: false,
		},
		{
			name: "valid test with packageurl",
			test: testsharder.Test{
				Test: build.Test{
					Name:       "test1",
					OS:         "fuchsia",
					PackageURL: "fuchsia-pkg://test1",
				},
				Runs:         5,
				RunAlgorithm: testsharder.KeepGoing,
			},
			expectErr: false,
		},
		{
			name: "valid test-pilot test with path and packageurl",
			test: testsharder.Test{
				Test: build.Test{
					Name:       "fuchsia-pkg://fuchsia.com/test1#meta/test1.cm",
					OS:         "linux",
					Path:       "test1_test1.cm_test.sh",
					PackageURL: "fuchsia-pkg://fuchsia.com/test1#meta/test1.cm",
				},
				Runs: 1,
			},
			expectErr: false,
		},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			err := validateTest(c.test)
			if c.expectErr != (err != nil) {
				t.Errorf("got error: %q, expectErr: %t", err, c.expectErr)
			}
		})
	}
}

func stdioPath(testName string, runIndex int) string {
	return filepath.Join(testOutDir(testName, runIndex), runtests.TestOutputFilename)
}

func testOutDir(testName string, runIndex int) string {
	return filepath.Join(testName, strconv.Itoa(runIndex))
}

func testDetails(name string, runIndex int, duration time.Duration, result runtests.TestStatus) runtests.TestDetails {
	return runtests.TestDetails{
		Name:   name,
		Status: result,
		TestResult: runtests.TestResult{
			OutputFiles: []string{runtests.TestOutputFilename},
			OutputDir:   testOutDir(name, runIndex),
		},
		DurationMillis: duration.Milliseconds(),
	}
}

func succeededTest(name string, runIndex int, duration time.Duration) runtests.TestDetails {
	return testDetails(name, runIndex, duration, runtests.TestSuccess)
}

func failedTest(name string, runIndex int, duration time.Duration) runtests.TestDetails {
	return testDetails(name, runIndex, duration, runtests.TestFailure)
}

func timedOutTest(name string, runIndex int, duration time.Duration) runtests.TestDetails {
	return testDetails(name, runIndex, duration, runtests.TestAborted)
}

func TestFilterTests(t *testing.T) {
	testCases := []struct {
		name                string
		tests               []testsharder.Test
		testAllowlistLength string
		testAllowlist       []string
		expectedResults     []testsharder.Test
		expectErr           bool
	}{
		{
			name:            "empty tests",
			tests:           []testsharder.Test{},
			expectedResults: []testsharder.Test{},
			expectErr:       false,
		},
		{
			name: "no test allowlist",
			tests: []testsharder.Test{
				{
					Test: build.Test{
						Name: "test1",
					},
				},
			},
			expectedResults: []testsharder.Test{
				{
					Test: build.Test{
						Name: "test1",
					},
				},
			},
		},
		{
			name: "valid test allowlist",
			tests: []testsharder.Test{
				{
					Test: build.Test{Name: "foo"},
				},
				{
					Test: build.Test{Name: "bar"},
				},
				{
					Test: build.Test{Name: "baz"},
				},
				{
					Test: build.Test{Name: "quux"},
				},
			},
			testAllowlistLength: "2",
			testAllowlist:       []string{"bar", "quux"},
			expectedResults: []testsharder.Test{
				{
					Test: build.Test{Name: "bar"},
				},
				{
					Test: build.Test{Name: "quux"},
				},
			},
		},
		{
			name: "test allowlist length is not an integer",
			tests: []testsharder.Test{
				{
					Test: build.Test{Name: "foo"},
				},
			},
			testAllowlistLength: "not an integer",
			testAllowlist:       []string{"bar", "quux"},
			expectErr:           true,
		},
		{
			name: "test allowlist length mismatch",
			tests: []testsharder.Test{
				{
					Test: build.Test{Name: "foo"},
				},
			},
			testAllowlistLength: "2",
			testAllowlist:       []string{"bar"},
			expectErr:           true,
		},
		{
			name: "test allowlist entry is an empty string",
			tests: []testsharder.Test{
				{
					Test: build.Test{Name: "foo"},
				},
			},
			testAllowlistLength: "1",
			testAllowlist:       []string{""},
			expectErr:           true,
		},
		{
			name: "test allowlist entry is not found in the test list",
			tests: []testsharder.Test{
				{
					Test: build.Test{Name: "foo"},
				},
			},
			testAllowlistLength: "1",
			testAllowlist:       []string{"bar"},
			expectErr:           true,
		},
	}
	for _, c := range testCases {
		t.Run(c.name, func(t *testing.T) {
			// Set the environment variables for the test.
			if c.testAllowlistLength != "" {
				t.Setenv(botanistconstants.TestAllowlistLengthEnvKey, c.testAllowlistLength)
			}
			for i, testName := range c.testAllowlist {
				t.Setenv(fmt.Sprintf(botanistconstants.TestAllowlistIndexEnvKeyTemplate, i), testName)
			}
			filteredTests, err := filterTests(c.tests)
			if c.expectErr != (err != nil) {
				t.Errorf("got error: %q, expectErr: %t", err, c.expectErr)
			}
			if !c.expectErr {
				if diff := cmp.Diff(c.expectedResults, filteredTests); diff != "" {
					t.Errorf("Wrong tests (-want +got):\n%s", diff)
				}
			}
		})
	}
}

func multipliedRun(details runtests.TestDetails) runtests.TestDetails {
	details.Tags = []build.TestTag{{Key: runtests.MultipliedRunTagKey, Value: "true"}}
	return details
}

func TestRunAndOutputTests(t *testing.T) {
	defaultDuration := time.Second
	perTestTimeout := 3 * time.Minute
	// A duration that slightly exceeds the total allowed runtime for each test.
	tooLong := perTestTimeout + testTimeoutGracePeriod + time.Second

	// Defines how the fake tester's Test() method should behave when running a
	// specified test.
	type testBehavior struct {
		// Whether running the test should return a (non-fatal) error.
		fail bool
		// Whether the test should hang indefinitely. Takes precedent over `fail`.
		hang bool
		// Whether the test should emit a fatal error.
		fatal bool
		// Whether the test should fail and also emit a fatal post-test error.
		failAndFatal bool
		// Whether the test should return a result with an empty status and no error.
		emptyStatus bool
		// Whether the test should return a connection error.
		connErr bool
		// Whether the test should return a nil result with a connection error
		// (matching FuchsiaSerialTester).
		nilResultConnErr bool
		// Whether the tester should fail to reconnect.
		failReconnect bool
		// The duration that the test will take to run.
		duration time.Duration
		// Data that the test should emit to stdout and stderr.
		stdout, stderr string
		// A file to write to the test out dir.
		outputfile string
		// Whether package resolution failed.
		pkgResolveFailed bool
		// The duration that package resolution will take.
		pkgResolutionDuration time.Duration
	}

	testCases := []struct {
		name string
		// The input tests for testrunner to run.
		tests []testsharder.Test
		// How the fake tester should behave when running each test, where keys
		// are of the form "test_name/run_index". Default is for the test to
		// pass with a duration of `defaultDuration`.
		behavior map[string]testBehavior
		// Don't impose a per-test timeout when running these tests.
		noTimeout bool
		// The test results that should be output.
		expectedResults []runtests.TestDetails
		// Mapping from relative filepath within the results dir to expected contents.
		expectedOutputs map[string]string
		// The error value that the function should return, as determined by errors.Is().
		wantErr bool
	}{
		{
			name: "no tests",
		},
		{
			name: "passed test",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			expectedResults: []runtests.TestDetails{
				succeededTest("foo", 0, defaultDuration),
			},
		},
		{
			name: "failed test",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {fail: true},
			},
			expectedResults: []runtests.TestDetails{
				failedTest("foo", 0, defaultDuration),
			},
		},
		{
			name: "timed out test",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {duration: tooLong},
			},
			expectedResults: []runtests.TestDetails{
				timedOutTest("foo", 0, tooLong),
			},
		},
		{
			name: "passed test with separate package resolution timeout",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo", PackageResolutionTimeoutSecs: 60},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {pkgResolutionDuration: tooLong},
			},
			expectedResults: []runtests.TestDetails{
				succeededTest("foo", 0, tooLong+defaultDuration),
			},
		},
		{
			name: "timed out test with separate package resolution timeout",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo", PackageResolutionTimeoutSecs: 60},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {duration: tooLong, pkgResolutionDuration: 60 * time.Second},
			},
			expectedResults: []runtests.TestDetails{
				timedOutTest("foo", 0, tooLong+60*time.Second),
			},
		},
		{
			name: "package resolution failed",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo", PackageResolutionTimeoutSecs: 60},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {pkgResolutionDuration: 60 * time.Second, pkgResolveFailed: true},
			},
			expectedResults: []runtests.TestDetails{
				func() runtests.TestDetails {
					d := failedTest("foo", 0, 60*time.Second)
					d.FailureReason = runtests.FailureReasonFromMessage("failed to setup test: package resolution failed")
					return d
				}(),
			},
		},
		{
			name: "many tests",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
				{
					Test:         build.Test{Name: "bar"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
				{
					Test:         build.Test{Name: "baz"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
				{
					Test:         build.Test{Name: "quux"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			expectedResults: []runtests.TestDetails{
				succeededTest("foo", 0, defaultDuration),
				succeededTest("bar", 0, defaultDuration),
				succeededTest("baz", 0, defaultDuration),
				succeededTest("quux", 0, defaultDuration),
			},
		},
		{
			name:      "no timeout set",
			noTimeout: true,
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
					Timeout:      -1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {duration: tooLong},
			},
			expectedResults: []runtests.TestDetails{
				// As long as they complete successfully within a finite
				// duration, tests should never be considered failures if
				// there's no timeout set.
				succeededTest("foo", 0, tooLong),
			},
		},
		{
			name: "stop on success",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnSuccess,
					// The test should stop as soon as it passes, even if it has
					// not yet reached `runs`.
					Runs: 10,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {fail: true},
				"foo/1": {fail: true},
			},
			expectedResults: []runtests.TestDetails{
				failedTest("foo", 0, defaultDuration),
				failedTest("foo", 1, defaultDuration),
				succeededTest("foo", 2, defaultDuration),
			},
		},
		{
			name: "stop on failure",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					// The test should stop as soon as it fails, even if is has
					// not yet reached `runs`.
					Runs: 10,
				},
			},
			behavior: map[string]testBehavior{
				"foo/5": {fail: true},
			},
			expectedResults: []runtests.TestDetails{
				multipliedRun(succeededTest("foo", 0, defaultDuration)),
				multipliedRun(succeededTest("foo", 1, defaultDuration)),
				multipliedRun(succeededTest("foo", 2, defaultDuration)),
				multipliedRun(succeededTest("foo", 3, defaultDuration)),
				multipliedRun(succeededTest("foo", 4, defaultDuration)),
				multipliedRun(failedTest("foo", 5, defaultDuration)),
			},
		},
		{
			name: "stop on failure fails on first run",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         5,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {fail: true},
			},
			expectedResults: []runtests.TestDetails{
				multipliedRun(failedTest("foo", 0, defaultDuration)),
			},
		},
		{
			name: "stop on success, runs exceeded",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         5,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {fail: true},
				"foo/1": {fail: true},
				// Throw in a timeout too just to be sure it's handled the same
				// as non-timeout failures.
				"foo/2": {duration: tooLong},
				"foo/3": {fail: true},
				"foo/4": {fail: true},
			},
			expectedResults: []runtests.TestDetails{
				failedTest("foo", 0, defaultDuration),
				failedTest("foo", 1, defaultDuration),
				timedOutTest("foo", 2, tooLong),
				failedTest("foo", 3, defaultDuration),
				failedTest("foo", 4, defaultDuration),
			},
		},
		{
			name: "stop on failure, runs exceeded",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         5,
				},
			},
			expectedResults: []runtests.TestDetails{
				multipliedRun(succeededTest("foo", 0, defaultDuration)),
				multipliedRun(succeededTest("foo", 1, defaultDuration)),
				multipliedRun(succeededTest("foo", 2, defaultDuration)),
				multipliedRun(succeededTest("foo", 3, defaultDuration)),
				multipliedRun(succeededTest("foo", 4, defaultDuration)),
			},
		},
		{
			name: "keep going with mixed passes and fails",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.KeepGoing,
					Runs:         5,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {fail: true},
				"foo/3": {fail: true},
			},
			expectedResults: []runtests.TestDetails{
				multipliedRun(failedTest("foo", 0, defaultDuration)),
				multipliedRun(succeededTest("foo", 1, defaultDuration)),
				multipliedRun(succeededTest("foo", 2, defaultDuration)),
				multipliedRun(failedTest("foo", 3, defaultDuration)),
				multipliedRun(succeededTest("foo", 4, defaultDuration)),
			},
		},
		{
			name: "multiple tests fail",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         1,
				},
				{
					Test:         build.Test{Name: "bar"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {fail: true},
				"bar/0": {fail: true},
			},
			expectedResults: []runtests.TestDetails{
				failedTest("foo", 0, defaultDuration),
				failedTest("bar", 0, defaultDuration),
			},
		},
		{
			name: "multiple tests with one failing until the last attempt",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         10,
				},
				{
					Test:         build.Test{Name: "bar"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         10,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {fail: true},
				"foo/1": {fail: true},
				"foo/2": {fail: true},
			},
			expectedResults: []runtests.TestDetails{
				failedTest("foo", 0, defaultDuration),
				succeededTest("bar", 0, defaultDuration),
				failedTest("foo", 1, defaultDuration),
				failedTest("foo", 2, defaultDuration),
				succeededTest("foo", 3, defaultDuration),
			},
		},
		{
			name: "multiple tests with one timing out then passing",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         2,
				},
				{
					Test:         build.Test{Name: "bar"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         2,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {duration: tooLong},
			},
			expectedResults: []runtests.TestDetails{
				timedOutTest("foo", 0, tooLong),
				succeededTest("bar", 0, defaultDuration),
				succeededTest("foo", 1, defaultDuration),
			},
		},
		{
			name: "multiple tests fail with retries",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         5,
				},
				{
					Test:         build.Test{Name: "bar"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         5,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {fail: true},
				"foo/1": {fail: true},
				"bar/0": {fail: true},
				"bar/1": {fail: true},
				"bar/2": {fail: true},
				"bar/3": {fail: true},
			},
			expectedResults: []runtests.TestDetails{
				failedTest("foo", 0, defaultDuration),
				failedTest("bar", 0, defaultDuration),
				failedTest("foo", 1, defaultDuration),
				failedTest("bar", 1, defaultDuration),
				succeededTest("foo", 2, defaultDuration),
				failedTest("bar", 2, defaultDuration),
				failedTest("bar", 3, defaultDuration),
				succeededTest("bar", 4, defaultDuration),
			},
		},
		{
			name: "stop repeating after secs",
			tests: []testsharder.Test{
				{
					Test:                   build.Test{Name: "foo"},
					RunAlgorithm:           testsharder.StopOnFailure,
					StopRepeatingAfterSecs: int((5 * defaultDuration).Seconds()),
					Runs:                   1000,
				},
			},
			expectedResults: []runtests.TestDetails{
				multipliedRun(succeededTest("foo", 0, defaultDuration)),
				multipliedRun(succeededTest("foo", 1, defaultDuration)),
				multipliedRun(succeededTest("foo", 2, defaultDuration)),
				multipliedRun(succeededTest("foo", 3, defaultDuration)),
				multipliedRun(succeededTest("foo", 4, defaultDuration)),
			},
		},
		{
			name: "stop repeating early on failure",
			tests: []testsharder.Test{
				{
					Test:                   build.Test{Name: "foo"},
					RunAlgorithm:           testsharder.StopOnFailure,
					StopRepeatingAfterSecs: int((5 * defaultDuration).Seconds()),
					Runs:                   1000,
				},
			},
			behavior: map[string]testBehavior{
				"foo/1": {fail: true},
			},
			expectedResults: []runtests.TestDetails{
				multipliedRun(succeededTest("foo", 0, defaultDuration)),
				multipliedRun(failedTest("foo", 1, defaultDuration)),
			},
		},
		{
			name: "test hangs on first attempt",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         5,
				},
				{
					Test:         build.Test{Name: "bar"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         5,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {hang: true, duration: tooLong},
			},
			expectedResults: []runtests.TestDetails{
				timedOutTest("foo", 0, tooLong),
				succeededTest("bar", 0, defaultDuration),
				succeededTest("foo", 1, defaultDuration),
			},
		},
		{
			name: "retries on connection error",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {connErr: true},
				"foo/1": {connErr: true},
			},
			expectedResults: []runtests.TestDetails{
				succeededTest("foo", 2, defaultDuration),
			},
		},
		{
			name: "retries on nil-result connection error",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {nilResultConnErr: true},
				"foo/1": {nilResultConnErr: true},
			},
			expectedResults: []runtests.TestDetails{
				succeededTest("foo", 0, defaultDuration),
			},
		},
		{
			name: "reconnect fails",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {connErr: true, failReconnect: true},
			},
			expectedResults: []runtests.TestDetails{},
			wantErr:         true,
		},
		{
			name: "reconnect succeeds, then fails",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {connErr: true},
				"foo/1": {connErr: true, failReconnect: true},
			},
			expectedResults: []runtests.TestDetails{},
			wantErr:         true,
		},
		{
			name: "fatal error running test",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         5,
				},
				{
					Test:         build.Test{Name: "bar"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         5,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {fail: true},
				"bar/1": {fatal: true},
			},
			// A fatal error should not be reported as a test failure since
			// fatal errors are generally not the fault of any one specific
			// test, but all previous results should still be reported.
			expectedResults: []runtests.TestDetails{
				failedTest("foo", 0, defaultDuration),
				multipliedRun(succeededTest("bar", 0, defaultDuration)),
				succeededTest("foo", 1, defaultDuration),
			},
			wantErr: true,
		},
		{
			name: "tester returns empty status",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {emptyStatus: true},
			},
			expectedResults: []runtests.TestDetails{},
			wantErr:         true,
		},
		{
			name: "test fails with fatal post-test error",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
				{
					Test:         build.Test{Name: "bar"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {failAndFatal: true},
			},
			// When a test completes with a failure and a post-test recovery
			// action (e.g., power cycling on exit code 40) returns a fatal
			// error, the failed test result should still be recorded before
			// stopping further tests.
			expectedResults: []runtests.TestDetails{
				failedTest("foo", 0, defaultDuration),
			},
			wantErr: true,
		},
		{
			name: "collects stdio",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         5,
				},
				{
					Test:         build.Test{Name: "bar"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         5,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {fail: true, stdout: "stdout0\n", stderr: "stderr0\n"},
				"foo/1": {duration: tooLong, stdout: "stdout1\n", stderr: "stderr1\n"},
				"foo/2": {stdout: "stdout2\n", stderr: "stderr2\n"},
				"bar/0": {stdout: "bar-stdout0\n", stderr: "bar-stderr0\n"},
			},
			expectedResults: []runtests.TestDetails{
				failedTest("foo", 0, defaultDuration),
				succeededTest("bar", 0, defaultDuration),
				timedOutTest("foo", 1, tooLong),
				succeededTest("foo", 2, defaultDuration),
			},
			expectedOutputs: map[string]string{
				// The fake tester writes to stdout before stderr, so stdout
				// always comes first.
				stdioPath("foo", 0): "stdout0\nstderr0\n",
				stdioPath("foo", 1): "stdout1\nstderr1\n",
				stdioPath("foo", 2): "stdout2\nstderr2\n",
				stdioPath("bar", 0): "bar-stdout0\nbar-stderr0\n",
			},
		},
		{
			name: "collects outputfiles",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         5,
				},
				{
					Test:         build.Test{Name: "bar"},
					RunAlgorithm: testsharder.StopOnSuccess,
					Runs:         5,
				},
			},
			behavior: map[string]testBehavior{
				"foo/0": {stdout: "stdout0\n", stderr: "stderr0\n", outputfile: "outputfile"},
				"bar/0": {stdout: "bar-stdout0\n", stderr: "bar-stderr0\n"},
			},
			expectedResults: []runtests.TestDetails{
				func() runtests.TestDetails {
					d := succeededTest("foo", 0, defaultDuration)
					// The output files found in the test out dir will
					// appear first in the list.
					d.OutputFiles = append([]string{"outputfile"}, d.OutputFiles...)
					return d
				}(),
				succeededTest("bar", 0, defaultDuration),
			},
			expectedOutputs: map[string]string{
				stdioPath("foo", 0): "stdout0\nstderr0\n",
				stdioPath("bar", 0): "bar-stdout0\nbar-stderr0\n",
				filepath.Join(testOutDir("foo", 0), "outputfile"): "outputs",
			},
		},
		{
			name: "affected test",
			tests: []testsharder.Test{
				{
					Test:         build.Test{Name: "foo"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
					Affected:     true,
				},
			},
			expectedResults: []runtests.TestDetails{
				func() runtests.TestDetails {
					d := succeededTest("foo", 0, defaultDuration)
					d.Affected = true
					return d
				}(),
			},
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			fakeClock := clock.NewFakeClock()
			ctx := clock.NewContext(context.Background(), fakeClock)

			// Make sure the test data is realistic and could actually pass
			// validation; there's not much point in testing bogus inputs since
			// it would fail validation before testrunner even started running
			// any tests.
			for i, test := range tc.tests {
				if test.Timeout == 0 {
					test.Timeout = perTestTimeout
				}
				// These fields aren't important for the purpose of this
				// function so we don't require that they be set by each test
				// case.
				test.OS = "linux"
				test.Path = filepath.Join("path", "to", test.Name)
				if err := validateTest(test); err != nil {
					t.Fatal(err)
				}
				tc.tests[i] = test
			}

			timeout := perTestTimeout
			if tc.noTimeout {
				timeout = 0
			}

			runCounts := make(map[string]int)
			testerForTest := func(testsharder.Test) (Tester, *[]runtests.DataSinkMap, error) {
				return &fakeTester{runTest: func(ctx context.Context, test testsharder.Test, stdout, stderr io.Writer, outdir string) (*runtests.TestDetails, error) {
					runIndex := runCounts[test.Name]
					runCounts[test.Name]++
					behavior := tc.behavior[fmt.Sprintf("%s/%d", test.Name, runIndex)]

					stdout.Write([]byte(behavior.stdout))
					stderr.Write([]byte(behavior.stderr))

					result := testResult(test, runtests.TestSuccess)

					if behavior.outputfile != "" {
						os.MkdirAll(outdir, os.ModePerm)
						os.WriteFile(filepath.Join(outdir, behavior.outputfile), []byte("outputs"), os.ModePerm)
						result.OutputDir = outdir
						result.OutputFiles = []string{behavior.outputfile}
					}

					if behavior.duration == 0 {
						behavior.duration = defaultDuration
					}
					fakeClock.Advance(behavior.duration)

					if behavior.hang {
						// Block forever (well, technically just until the test
						// ends and the Cleanup callback executes, since we
						// don't want to leak goroutines).
						c := make(chan struct{})
						t.Cleanup(func() { close(c) })
						<-c
						result.Status = runtests.TestAborted
						return result, nil
					} else if behavior.fatal {
						return nil, fmt.Errorf("fatal error")
					} else if behavior.emptyStatus {
						result.Status = ""
						return result, nil
					} else if behavior.failAndFatal {
						result.Status = runtests.TestFailure
						return result, fmt.Errorf("fatal error after test failure")
					} else if behavior.fail {
						result.Status = runtests.TestFailure
						return result, nil
					} else if behavior.connErr {
						result.Status = runtests.TestFailure
						return result, connectionError{fmt.Errorf("conn err")}
					} else if behavior.nilResultConnErr {
						return nil, connectionError{fmt.Errorf("conn err")}
					}

					if timeout > 0 && behavior.duration >= timeout {
						// If the test is expected to time out, make sure to
						// wait until the context gets canceled before exiting
						// so we know that we've already hit the timeout
						// handler. Otherwise there's a race condition between
						// this function exiting and the timeout handler
						// triggering.
						<-ctx.Done()
					}
					return result, nil
				}, reconnect: func(ctx context.Context, test testsharder.Test) error {
					runIndex := runCounts[test.Name] - 1
					behavior := tc.behavior[fmt.Sprintf("%s/%d", test.Name, runIndex)]
					if behavior.failReconnect {
						return fmt.Errorf("reconnect failed")
					}
					return nil
				}, setupTest: func(ctx context.Context, test testsharder.Test) error {
					runIndex := runCounts[test.Name]
					behavior := tc.behavior[fmt.Sprintf("%s/%d", test.Name, runIndex)]
					if behavior.pkgResolutionDuration > 0 {
						fakeClock.Advance(behavior.pkgResolutionDuration)
					}
					if behavior.pkgResolveFailed {
						return fmt.Errorf("package resolution failed")
					}
					return nil
				}}, &[]runtests.DataSinkMap{}, nil
			}

			resultsDir := mkdtemp(t, "results")
			outputs, err := CreateTestOutputs(tap.NewProducer(io.Discard), resultsDir)
			if err != nil {
				t.Fatal(err)
			}

			origRetryBackoff := connectionErrorRetryBackoff
			defer func() {
				connectionErrorRetryBackoff = origRetryBackoff
			}()
			connectionErrorRetryBackoff = &retry.ZeroBackoff{}

			cleanup, err := runAndOutputTests(ctx, tc.tests, testerForTest, outputs, resultsDir, nil, nil, nil, botanist.Experiments{})
			cleanup()
			if tc.wantErr != (err != nil) {
				t.Errorf("want err: %t, got %s", tc.wantErr, err)
			}
			opts := cmp.Options{
				cmpopts.EquateEmpty(),
				cmpopts.IgnoreFields(runtests.TestDetails{}, "StartTime"),
			}
			if diff := cmp.Diff(tc.expectedResults, outputs.Summary.Tests, opts...); diff != "" {
				t.Errorf("test results diff (-want +got): %s", diff)
			}
			for path, want := range tc.expectedOutputs {
				got, err := os.ReadFile(filepath.Join(resultsDir, path))
				if err != nil {
					t.Errorf("Error reading expected output file %q: %s", path, err)
					continue
				}
				if diff := cmp.Diff(want, string(got)); diff != "" {
					t.Errorf("File contents diff (-want +got): %s", diff)
				}
			}
		})
	}
}

// mkdtemp creates a new temporary directory within t.TempDir.
func mkdtemp(t *testing.T, pattern string) string {
	t.Helper()
	dir, err := os.MkdirTemp(t.TempDir(), pattern)
	if err != nil {
		t.Fatal(err)
	}
	return dir
}

type fuchsiaTarget struct {
	targets.Emulator
	sshControlMasterRunning bool
}

func (t *fuchsiaTarget) SSHControlMasterRunning() bool {
	return t.sshControlMasterRunning
}

func (t *fuchsiaTarget) SSHControlMasterPath() string {
	return ""
}

func (t *fuchsiaTarget) SetupSSHControlMaster(_ context.Context, _, _ string) (func(), error) {
	t.sshControlMasterRunning = true
	return func() {}, nil
}

func (t *fuchsiaTarget) ResolveIP() error {
	return nil
}

func (t *fuchsiaTarget) IPv4() (net.IP, error) {
	return nil, nil
}

func (t *fuchsiaTarget) IPv6() (*net.IPAddr, error) {
	return nil, nil
}

func (t *fuchsiaTarget) GetFFX() *targets.FFXInstance {
	return nil
}

func TestExecute(t *testing.T) {
	tests := []testsharder.Test{
		{
			Test: build.Test{
				Name:       "bar",
				OS:         "fuchsia",
				PackageURL: "fuchsia-pkg://foo/bar.cm",
			},
			RunAlgorithm: testsharder.StopOnFailure,
			Runs:         2,
		}, {
			Test: build.Test{
				Name:       "baz",
				Path:       "/foo/baz",
				OS:         "fuchsia",
				PackageURL: "fuchsia-pkg://foo/baz.cm",
			},
			RunAlgorithm: testsharder.StopOnSuccess,
			Runs:         2,
		},
	}
	cases := []struct {
		name             string
		sshKeyFile       string
		serialSocketPath string
		wantErr          bool
		useFFX           bool
	}{
		{
			name:             "serial tester",
			serialSocketPath: "socketpath",
		},
		{
			name:             "nil serial tester",
			serialSocketPath: "socketpath",
			wantErr:          true,
		},
		{
			name:    "missing socket path",
			wantErr: true,
		},
		{
			name:       "use ffx",
			sshKeyFile: "sshkey",
			useFFX:     true,
		},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			// Revert fakes.
			oldSerialTester := serialTester
			oldFFXInstance := ffxInstance
			defer func() {
				serialTester = oldSerialTester
				ffxInstance = oldFFXInstance
			}()
			fuchsiaTester := &fakeTester{}
			serialTester = func(_ context.Context, _ string) (Tester, error) {
				if c.wantErr {
					return nil, fmt.Errorf("failed to get tester")
				}
				return fuchsiaTester, nil
			}
			ffx := &ffxutil.MockFFXInstance{}
			ffxInstance = func(_ context.Context, _ *ffxutil.FFXInstance, _ botanist.Experiments, _ targets.FuchsiaTarget) (FFXInstance, error) {
				if c.useFFX {
					return ffx, nil
				}
				return nil, nil
			}

			var buf bytes.Buffer
			producer := tap.NewProducer(&buf)
			o, err := CreateTestOutputs(producer, mkdtemp(t, "outputs"))
			if err != nil {
				t.Fatal(err)
			}
			defer o.Close()
			target := &fuchsiaTarget{}
			testbedConfig := []any{
				targets.FuchsiaTestbedConfig{Nodename: "target1", IPv4: "0.0.0.0", IPv6: "::"},
				"non-fuchsia-target",
				targets.FuchsiaTestbedConfig{Nodename: targets.DefaultEmulatorNodename, IPv4: "0.0.0.0", IPv6: "::"},
			}
			oldReconnect := ffxTesterReconnect
			defer func() { ffxTesterReconnect = oldReconnect }()
			reconnect := false
			ffxTesterReconnect = func(t *FFXTester, ctx context.Context) error {
				if !reconnect {
					reconnect = true
					return fmt.Errorf("failed to reconnect")
				}
				return nil
			}
			expectedTestbedConfig := make([]any, 3)
			copy(expectedTestbedConfig, testbedConfig)
			testrunnerOpts := Options{SnapshotFile: "snapshot.zip", FuchsiaTarget: target, TestbedConfig: testbedConfig}
			if c.useFFX {
				if _, err := ffx.WriteRunResult(build.TestList{}, filepath.Join(o.OutDir, "early-boot-profiles")); err != nil {
					t.Errorf("failed to write early-boot profiles: %s", err)
				}
			}
			err = execute(context.Background(), tests, o, net.IPAddr{}, c.sshKeyFile, c.serialSocketPath, t.TempDir(), testrunnerOpts)
			if c.wantErr {
				if err == nil {
					t.Errorf("got nil error, want an error for failing to initialize a tester")
				}
				return
			}
			if err != nil {
				t.Errorf("got error: %v", err)
			}

			if c.sshKeyFile != "" && !target.SSHControlMasterRunning() {
				t.Errorf("ssh controlmaster not running when it should be")
			} else if c.sshKeyFile == "" && target.SSHControlMasterRunning() {
				t.Errorf("ssh controlmaster running when it shouldn't be")
			}
			if c.useFFX {
				// The fake target returns nil IP addresses so we should expect
				// the testbed config to have the addresses cleared for the emulator
				// target.
				expectedTestbedConfig[2] = targets.FuchsiaTestbedConfig{Nodename: targets.DefaultEmulatorNodename}
			}
			if diff := cmp.Diff(expectedTestbedConfig, testbedConfig); diff != "" {
				t.Errorf("Unexpected testbed config (-want +got):\n%s", diff)
			}

			funcCalls := strings.Join(fuchsiaTester.funcCalls, ",")
			testCount := strings.Count(funcCalls, testFunc)
			expectedTestCount := 3
			if c.useFFX {
				testCount = strings.Count(strings.Join(ffx.CmdsCalled, ","), "test")
			}
			copySinksCount := strings.Count(funcCalls, copySinksFunc)
			snapshotCount := strings.Count(funcCalls, runSnapshotFunc)
			expectedCopySinksCount := 1
			if c.useFFX {
				snapshotCount = strings.Count(strings.Join(ffx.CmdsCalled, ","), "snapshot")
				expectedCopySinksCount = 0
			}
			closeCount := strings.Count(funcCalls, closeFunc)
			expectedCloseCount := 1
			if c.useFFX {
				expectedCloseCount = 0
			}
			if testCount != expectedTestCount {
				t.Errorf("ran %d tests, want: %d", testCount, expectedTestCount)
			}
			if copySinksCount != expectedCopySinksCount {
				t.Errorf("ran CopySinks %d times, want: %d", copySinksCount, expectedCopySinksCount)
			}
			if snapshotCount != 1 {
				t.Errorf("ran RunSnapshot %d times, want: 1", snapshotCount)
			}
			if closeCount != expectedCloseCount {
				t.Errorf("ran Close %d times, want: %d", closeCount, expectedCloseCount)
			}
			// Ensure CopySinks, RunSnapshot, and Close are run after all calls to Test.
			if !c.useFFX {
				numLastCalls := 3
				lastCalls := fuchsiaTester.funcCalls[len(fuchsiaTester.funcCalls)-numLastCalls:]
				expectedLastCalls := []string{runSnapshotFunc, copySinksFunc, closeFunc}
				if diff := cmp.Diff(expectedLastCalls, lastCalls); diff != "" {
					t.Errorf("Unexpected command run (-want +got):\n%s", diff)
				}
			}
		})
	}
}

func TestScaleTestTimeout(t *testing.T) {
	testcases := []struct {
		name            string
		scaleFactor     string
		timeout         time.Duration
		expectedTimeout time.Duration
	}{
		{
			name:            "no scale factor",
			timeout:         time.Minute,
			expectedTimeout: time.Minute,
		}, {
			name:            "scale by 10",
			scaleFactor:     "10",
			timeout:         time.Minute,
			expectedTimeout: 10 * time.Minute,
		}, {
			name:            "invalid scale factor just returns orig timeout",
			scaleFactor:     "not a number",
			timeout:         time.Minute,
			expectedTimeout: time.Minute,
		},
	}

	for _, tc := range testcases {
		t.Run(tc.name, func(t *testing.T) {
			origScaleFactor := os.Getenv(constants.TestTimeoutScaleFactor)
			defer func() {
				if err := os.Setenv(constants.TestTimeoutScaleFactor, origScaleFactor); err != nil {
					t.Logf("failed to reset %s to %s", constants.TestTimeoutScaleFactor, origScaleFactor)
				}
			}()
			os.Setenv(constants.TestTimeoutScaleFactor, tc.scaleFactor)
			got := ScaleTestTimeout(tc.timeout)
			if got != tc.expectedTimeout {
				t.Errorf("got: %v, want: %v", got, tc.expectedTimeout)
			}
		})
	}
}

func TestRunHealthCheckWithoutDMC(t *testing.T) {
	t.Setenv(botanistconstants.NodenameEnvKey, "fuchsia-gce-instance")
	t.Setenv(constants.DMCPathEnvKey, "")

	reconnectErr := fmt.Errorf("reconnect failed")
	tester := &fakeTester{
		reconnect: func(context.Context, testsharder.Test) error {
			return reconnectErr
		},
	}
	if err := runHealthCheck(context.Background(), tester); err != reconnectErr {
		t.Errorf("runHealthCheck() = %v, want %v", err, reconnectErr)
	}
}

func TestExecuteSkipsFinalizeForSerialTester(t *testing.T) {
	t.Setenv(botanistconstants.NodenameEnvKey, "fuchsia-device")
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	serial, socket := serialAndSocket()
	defer serial.Close()
	defer socket.Close()

	// Construct a real *FuchsiaSerialTester with an empty serialSocketPath: if
	// execute() called finalize() -> Reconnect(), execute() would fail.
	oldSerialTester := serialTester
	defer func() { serialTester = oldSerialTester }()
	serialTester = func(_ context.Context, _ string) (Tester, error) {
		return &FuchsiaSerialTester{socket: socket}, nil
	}

	test := testsharder.Test{
		Test: build.Test{
			Name: "myfoo",
			Path: "foo",
			OS:   "fuchsia",
		},
		Runs: 1,
	}

	go func() {
		expectedCmd := "\r\nruntests foo\r\n"
		buf := make([]byte, len(expectedCmd))
		if _, err := io.ReadFull(serial, buf); err != nil {
			return
		}
		_, _ = io.WriteString(serial, runtests.StartedSignature+test.Name+"\n"+runtests.SuccessSignature+test.Name+"\n")
	}()

	o, err := CreateTestOutputs(tap.NewProducer(io.Discard), mkdtemp(t, "outputs"))
	if err != nil {
		t.Fatal(err)
	}
	defer o.Close()

	err = execute(ctx, []testsharder.Test{test}, o, net.IPAddr{}, "", "unused-socket-path", t.TempDir(), Options{
		UseSerial:     true,
		SnapshotFile:  "snapshot.zip",
		FuchsiaTarget: &fuchsiaTarget{},
	})
	if err != nil {
		t.Fatalf("execute() with *FuchsiaSerialTester returned unexpected error: %v", err)
	}
}

func TestExecuteTestPilotPackageResolution(t *testing.T) {
	cases := []struct {
		name       string
		resolveErr error
		wantStatus runtests.TestStatus
		wantRunCmd bool
	}{
		{
			name:       "pre-resolves package outside test timeout and passes",
			wantStatus: runtests.TestSuccess,
			wantRunCmd: true,
		},
		{
			name:       "proceeds with full test timeout when package resolution times out",
			resolveErr: fmt.Errorf("ffx target package resolve: %w", context.DeadlineExceeded),
			wantStatus: runtests.TestSuccess,
			wantRunCmd: true,
		},
		{
			name:       "fails test without running subprocess on non-timeout resolution error",
			resolveErr: errors.New("package not found"),
			wantStatus: runtests.TestFailure,
			wantRunCmd: false,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			oldFFXInstance := ffxInstance
			oldNewRunner := newRunner
			t.Cleanup(func() {
				ffxInstance = oldFFXInstance
				newRunner = oldNewRunner
			})

			fakeClock := clock.NewFakeClock()
			ctx := clock.NewContext(context.Background(), fakeClock)

			const (
				testPilotPath    = "zircon-guest-smoke-tests_zircon_guest_smoke_tests.cm_test.sh"
				hostTestPath     = "host_x64/pure_host_test"
				testPilotTimeout = 7 * time.Second
				hostTestTimeout  = 13 * time.Second
			)
			outerTestPilotTimeout := testPilotTimeout + testTimeoutGracePeriod

			type cmdRunRecord struct {
				cmd       []string
				remaining time.Duration
			}
			var events []string
			var resolvedURLs []string
			var resolveRemaining time.Duration
			var cmdRuns []cmdRunRecord

			ffx := &fakePackageResolveFFX{
				MockFFXInstance: &ffxutil.MockFFXInstance{},
				onResolve: func(resolveCtx context.Context, packageURL string) error {
					events = append(events, "resolve:"+packageURL)
					resolvedURLs = append(resolvedURLs, packageURL)
					if deadline, ok := resolveCtx.Deadline(); ok {
						resolveRemaining = time.Until(deadline)
					}
					// Simulate package + subpackage resolution taking longer than
					// outerTestTimeout (test.Timeout + testTimeoutGracePeriod = 37s).
					// Because SetupTest runs before runTestOnce arms clock.After(ctx,
					// outerTestTimeout), advancing past outerTestTimeout must not abort
					// the test.
					fakeClock.Advance(outerTestPilotTimeout + 10*time.Second)
					return tc.resolveErr
				},
			}
			ffxInstance = func(_ context.Context, _ *ffxutil.FFXInstance, _ botanist.Experiments, _ targets.FuchsiaTarget) (FFXInstance, error) {
				return ffx, nil
			}

			var runner *fakeCmdRunner
			runner = &fakeCmdRunner{
				onRun: func(runCtx context.Context) {
					cmd := append([]string(nil), runner.lastCmd...)
					events = append(events, "run:"+strings.Join(cmd, " "))
					var remaining time.Duration
					if deadline, ok := runCtx.Deadline(); ok {
						remaining = time.Until(deadline)
					}
					cmdRuns = append(cmdRuns, cmdRunRecord{
						cmd:       cmd,
						remaining: remaining,
					})
					if len(cmd) > 0 && cmd[0] == "./"+testPilotPath {
						// Advance almost to outerTestTimeout to verify the test-pilot
						// run receives its full outerTestTimeout budget after SetupTest
						// without prematurely firing clock.After.
						fakeClock.Advance(outerTestPilotTimeout - time.Second)
					} else {
						fakeClock.Advance(time.Second)
					}
				},
			}
			newRunner = func(dir string, env []string) cmdRunner {
				return runner
			}

			tests := []testsharder.Test{
				{
					Test: build.Test{
						Name:                         "fuchsia-pkg://fuchsia.com/zircon-guest-smoke-tests#meta/zircon_guest_smoke_tests.cm",
						OS:                           "linux",
						Path:                         testPilotPath,
						PackageURL:                   "fuchsia-pkg://fuchsia.com/zircon-guest-smoke-tests#meta/zircon_guest_smoke_tests.cm",
						PackageResolutionTimeoutSecs: 660,
					},
					Timeout:      testPilotTimeout,
					Runs:         1,
					RunAlgorithm: testsharder.StopOnFailure,
				},
				{
					Test: build.Test{
						Name: hostTestPath,
						OS:   "linux",
						Path: hostTestPath,
					},
					Timeout:      hostTestTimeout,
					Runs:         1,
					RunAlgorithm: testsharder.StopOnFailure,
				},
			}

			var buf bytes.Buffer
			producer := tap.NewProducer(&buf)
			o, err := CreateTestOutputs(producer, mkdtemp(t, "outputs"))
			if err != nil {
				t.Fatal(err)
			}
			defer o.Close()

			if _, err := ffx.WriteRunResult(build.TestList{}, filepath.Join(o.OutDir, "early-boot-profiles")); err != nil {
				t.Fatalf("failed to write early-boot profiles: %s", err)
			}

			target := &fuchsiaTarget{sshControlMasterRunning: true}
			err = execute(ctx, tests, o, net.IPAddr{}, "sshkey", "", t.TempDir(), Options{
				SnapshotFile:  "snapshot.zip",
				FuchsiaTarget: target,
			})
			if err != nil {
				t.Fatalf("execute() got unexpected error: %s", err)
			}

			wantResolvedURLs := []string{"fuchsia-pkg://fuchsia.com/zircon-guest-smoke-tests"}
			if diff := cmp.Diff(resolvedURLs, wantResolvedURLs); diff != "" {
				t.Errorf("resolved URLs diff (-got +want):\n%s", diff)
			}
			if diff := resolveRemaining - 660*time.Second; diff < -10*time.Second || diff > 10*time.Second {
				t.Errorf("PackageResolve timeout remaining = %v, want ~660s", resolveRemaining)
			}

			// Expect the 2 executed tests plus the synthetic early_boot_sinks entry recorded during finalize.
			if len(o.Summary.Tests) != 3 {
				t.Fatalf("got %d test results, want 3", len(o.Summary.Tests))
			}
			if o.Summary.Tests[0].Status != tc.wantStatus {
				t.Errorf("test-pilot test status = %s, want %s (failure reason: %v)", o.Summary.Tests[0].Status, tc.wantStatus, o.Summary.Tests[0].FailureReason)
			}
			if o.Summary.Tests[1].Status != runtests.TestSuccess {
				t.Errorf("pure host test status = %s, want %s", o.Summary.Tests[1].Status, runtests.TestSuccess)
			}
			if o.Summary.Tests[2].Name != earlyBootSinksTestName {
				t.Errorf("third test result = %q, want %q", o.Summary.Tests[2].Name, earlyBootSinksTestName)
			}

			if tc.wantRunCmd {
				wantEvents := []string{
					"resolve:fuchsia-pkg://fuchsia.com/zircon-guest-smoke-tests",
					"run:./" + testPilotPath,
					"run:./" + hostTestPath,
				}
				if diff := cmp.Diff(events, wantEvents); diff != "" {
					t.Errorf("execution order diff (-got +want):\n%s", diff)
				}
				if len(cmdRuns) != 2 {
					t.Fatalf("got %d subprocess runs, want 2", len(cmdRuns))
				}
				if diff := cmdRuns[0].remaining - testPilotTimeout; diff < -2*time.Second || diff > 2*time.Second {
					t.Errorf("test-pilot subprocess timeout remaining = %v, want ~%v", cmdRuns[0].remaining, testPilotTimeout)
				}
				if diff := cmdRuns[1].remaining - hostTestTimeout; diff < -2*time.Second || diff > 2*time.Second {
					t.Errorf("host test subprocess timeout remaining = %v, want ~%v", cmdRuns[1].remaining, hostTestTimeout)
				}
			} else {
				wantEvents := []string{
					"resolve:fuchsia-pkg://fuchsia.com/zircon-guest-smoke-tests",
					"run:./" + hostTestPath,
				}
				if diff := cmp.Diff(events, wantEvents); diff != "" {
					t.Errorf("execution order diff (-got +want):\n%s", diff)
				}
				if len(cmdRuns) != 1 {
					t.Fatalf("got %d subprocess runs, want 1", len(cmdRuns))
				}
				if diff := cmdRuns[0].remaining - hostTestTimeout; diff < -2*time.Second || diff > 2*time.Second {
					t.Errorf("host test subprocess timeout remaining = %v, want ~%v", cmdRuns[0].remaining, hostTestTimeout)
				}
			}
		})
	}
}

func TestExecuteBootTestEmulatorStdout(t *testing.T) {
	tmpDir := t.TempDir()
	scriptPath := filepath.Join(tmpDir, "boot_test.sh")
	const testLine = "serial line from boot test\n"
	if err := os.WriteFile(scriptPath, []byte("#!/bin/sh\nprintf '"+testLine+"'\n"), 0o755); err != nil {
		t.Fatal(err)
	}

	testOS := "linux"
	if runtime.GOOS == "darwin" {
		testOS = "mac"
	}

	testCases := []struct {
		name           string
		nodename       string
		isBootTest     bool
		wantTaskStdout string
	}{
		{
			name:           "boot test on emulator suppresses task stdout",
			nodename:       targets.DefaultEmulatorNodename,
			isBootTest:     true,
			wantTaskStdout: "",
		},
		{
			name:           "non-boot subprocess test on emulator forwards task stdout",
			nodename:       targets.DefaultEmulatorNodename,
			isBootTest:     false,
			wantTaskStdout: "test0: " + testLine,
		},
		{
			name:           "boot test on device forwards task stdout",
			nodename:       "fuchsia-device-node",
			isBootTest:     true,
			wantTaskStdout: "test0: " + testLine,
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv(botanistconstants.NodenameEnvKey, tc.nodename)
			o, err := CreateTestOutputs(tap.NewProducer(io.Discard), mkdtemp(t, "outputs"))
			if err != nil {
				t.Fatal(err)
			}
			defer o.Close()

			var taskStdout strings.Builder
			ctx := streams.ContextWithStdout(t.Context(), botanist.NewLockedWriter(&taskStdout))
			test := testsharder.Test{
				Test: build.Test{
					Name: "boot_test",
					Path: "boot_test.sh",
					OS:   testOS,
				},
				Runs: 1,
			}
			err = execute(ctx, []testsharder.Test{test}, o, net.IPAddr{}, "", "", t.TempDir(), Options{
				LocalWD:    tmpDir,
				IsBootTest: tc.isBootTest,
			})
			if err != nil {
				t.Fatalf("execute() error: %s", err)
			}
			if len(o.Summary.Tests) != 1 {
				t.Fatalf("len(o.Summary.Tests) = %d, want 1", len(o.Summary.Tests))
			}
			stdioPath := filepath.Join(o.OutDir, o.Summary.Tests[0].OutputDir, runtests.TestOutputFilename)
			stdioBytes, err := os.ReadFile(stdioPath)
			if err != nil {
				t.Fatalf("os.ReadFile(%q) error: %s", stdioPath, err)
			}
			if string(stdioBytes) != testLine {
				t.Errorf("recorded stdio = %q, want %q", string(stdioBytes), testLine)
			}
			if taskStdout.String() != tc.wantTaskStdout {
				t.Errorf("taskStdout = %q, want %q", taskStdout.String(), tc.wantTaskStdout)
			}
		})
	}
}

func TestRunTestOnceCanceledDuringSetupTest(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	tester := &fakeTester{
		setupTest: func(_ context.Context, _ testsharder.Test) error {
			cancel()
			return fmt.Errorf("failed to resolve package: %w", context.Canceled)
		},
	}
	test := testsharder.Test{
		Test: build.Test{
			Name:       "fuchsia-pkg://fuchsia.com/foo#meta/foo.cm",
			OS:         "linux",
			Path:       "foo_test.sh",
			PackageURL: "fuchsia-pkg://fuchsia.com/foo#meta/foo.cm",
		},
		Runs: 1,
	}
	result, err := runTestOnce(ctx, test, tester, t.TempDir(), 0, true)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("runTestOnce() err = %v, want %s", err, context.Canceled)
	}
	if result != nil {
		t.Errorf("runTestOnce() result = %v, want nil on parent context cancellation", result)
	}
}

func TestRunTestOnceBareHostTestLifecycle(t *testing.T) {
	const gtestPass = "[==========] Running 1 test from 1 test suite.\n[       OK ] Suite.Case (1 ms)\n"
	const gtestFail = "[==========] Running 1 test from 1 test suite.\n[  FAILED  ] Suite.Case (1 ms)\n"

	for _, tc := range []struct {
		name         string
		script       string
		skipExitCode int
		wantSetup    *bool
		wantTeardown *bool
		wantExitCode *int
	}{
		{
			name:         "passing bare gtest/zxtest host test",
			script:       fmt.Sprintf("#!/bin/sh\nprintf %q\nexit 0\n", gtestPass),
			wantSetup:    new(true),
			wantTeardown: new(true),
			wantExitCode: new(0),
		},
		{
			name:         "bare host test crashes after passing cases (e.g. exit 139)",
			script:       fmt.Sprintf("#!/bin/sh\nprintf %q\nexit 139\n", gtestPass),
			wantSetup:    new(true),
			wantTeardown: new(false),
			wantExitCode: new(139),
		},
		{
			name:         "bare gtest host test with failed case (exit 1)",
			script:       fmt.Sprintf("#!/bin/sh\nprintf %q\nexit 1\n", gtestFail),
			wantSetup:    new(true),
			wantTeardown: new(true),
			wantExitCode: new(1),
		},
		{
			name:         "bare zxtest host test with failed case (exit 255)",
			script:       fmt.Sprintf("#!/bin/sh\nprintf %q\nexit 255\n", gtestFail),
			wantSetup:    new(true),
			wantTeardown: new(true),
			wantExitCode: new(255),
		},
		{
			name:         "bare host test exits 1 with all cases passing",
			script:       fmt.Sprintf("#!/bin/sh\nprintf %q\nexit 1\n", gtestPass),
			wantSetup:    new(true),
			wantTeardown: new(false),
			wantExitCode: new(1),
		},
		{
			name:         "single-case bare host test (no parsed cases) leaves lifecycle unset",
			script:       "#!/bin/sh\necho 'plain failure'\nexit 1\n",
			wantSetup:    nil,
			wantTeardown: nil,
			wantExitCode: nil,
		},
		{
			name:         "skipped bare host test leaves lifecycle unset",
			script:       fmt.Sprintf("#!/bin/sh\nprintf %q\nexit 77\n", gtestPass),
			skipExitCode: 77,
			wantSetup:    nil,
			wantTeardown: nil,
			wantExitCode: nil,
		},
		{
			name:         "test writing summary file keeps its own lifecycle untouched",
			script:       fmt.Sprintf("#!/bin/sh\nprintf %q\nprintf '{\"cases\":[{\"display_name\":\"Suite.Case\",\"status\":\"PASS\"}],\"setup_succeeded\":true}' > \"$TEST_OUTPUT_SUMMARY_PATH\"\nexit 1\n", gtestPass),
			wantSetup:    new(true),
			wantTeardown: nil,
			wantExitCode: nil,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			tmpDir := t.TempDir()
			scriptPath := filepath.Join(tmpDir, "test.sh")
			if err := os.WriteFile(scriptPath, []byte(tc.script), 0o755); err != nil {
				t.Fatal(err)
			}
			tester, err := NewSubprocessTester(SubprocessTesterOptions{
				Dir:       tmpDir,
				Env:       os.Environ(),
				OutputDir: t.TempDir(),
			})
			if err != nil {
				t.Fatal(err)
			}
			test := testsharder.Test{
				Test: build.Test{
					Name:                tc.name,
					Path:                "test.sh",
					OS:                  "linux",
					SkippedTestExitCode: tc.skipExitCode,
				},
				Runs: 1,
			}
			result, err := runTestOnce(t.Context(), test, tester, t.TempDir(), 0, true)
			if err != nil {
				t.Fatalf("runTestOnce() unexpected error: %s", err)
			}
			if diff := cmp.Diff(result.SetupSucceeded, tc.wantSetup); diff != "" {
				t.Errorf("unexpected SetupSucceeded (-got +want):\n%s", diff)
			}
			if diff := cmp.Diff(result.TeardownSucceeded, tc.wantTeardown); diff != "" {
				t.Errorf("unexpected TeardownSucceeded (-got +want):\n%s", diff)
			}
			if diff := cmp.Diff(result.ExitCode, tc.wantExitCode); diff != "" {
				t.Errorf("unexpected ExitCode (-got +want):\n%s", diff)
			}
		})
	}
}

func TestRunHealthCheckRunsUSBDiagBeforePowerCycle(t *testing.T) {
	t.Setenv(botanistconstants.NodenameEnvKey, "device-nodename")
	t.Setenv(constants.DMCPathEnvKey, "/path/to/dmc")

	for _, tc := range []struct {
		name           string
		usbDiagErr     error
		usbDiagTimeout time.Duration
		hangUSBDiag    bool
		wantLogSubstrs []string
	}{
		{
			name: "logs stdout and stderr before set-power-state",
			wantLogSubstrs: []string{
				"dmc usb-diag stdout:\nusb diag stdout",
				"dmc usb-diag stderr:\nusb diag stderr",
			},
		},
		{
			name:       "usb-diag error does not block set-power-state",
			usbDiagErr: errors.New("usb-diag failed"),
			wantLogSubstrs: []string{
				"dmc usb-diag failed: usb-diag failed",
			},
		},
		{
			name:           "usb-diag timeout does not block set-power-state",
			usbDiagTimeout: time.Millisecond,
			hangUSBDiag:    true,
			wantLogSubstrs: []string{
				"dmc usb-diag failed:",
			},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if tc.usbDiagTimeout > 0 {
				oldTimeout := dmcUsbDiagTimeout
				dmcUsbDiagTimeout = tc.usbDiagTimeout
				t.Cleanup(func() {
					dmcUsbDiagTimeout = oldTimeout
				})
			}

			runner := &fakeCmdRunner{
				runErrs: []error{tc.usbDiagErr, nil},
			}
			runner.onRunCmd = func(ctx context.Context, cmd []string, opts subprocess.RunOptions) {
				if len(cmd) > 1 && cmd[1] == "usb-diag" {
					if opts.Stdout != nil {
						_, _ = opts.Stdout.Write([]byte("usb diag stdout\n"))
					}
					if opts.Stderr != nil {
						_, _ = opts.Stderr.Write([]byte("usb diag stderr\n"))
					}
					if tc.hangUSBDiag {
						<-ctx.Done()
					}
				}
			}
			oldNewRunner := newRunner
			t.Cleanup(func() {
				newRunner = oldNewRunner
			})
			newRunner = func(string, []string) cmdRunner {
				return runner
			}

			reconnectCalls := 0
			tester := &fakeTester{
				reconnect: func(context.Context, testsharder.Test) error {
					reconnectCalls++
					if reconnectCalls == 1 {
						return errors.New("reconnect failed")
					}
					return nil
				},
			}

			var logBuf bytes.Buffer
			logCtx := logger.WithLogger(
				context.Background(),
				logger.NewLogger(logger.InfoLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, ""),
			)
			if err := runHealthCheck(logCtx, tester); err != nil {
				t.Fatalf("runHealthCheck() = %v, want nil", err)
			}
			wantCmds := [][]string{
				{"/path/to/dmc", "usb-diag", "-nodename", "device-nodename", "-timeout", "5"},
				{"/path/to/dmc", "set-power-state", "--nodename", "device-nodename", "--state", "cycle"},
			}
			if diff := cmp.Diff(wantCmds, runner.cmds); diff != "" {
				t.Errorf("Unexpected commands (-want +got):\n%s", diff)
			}
			for _, substr := range tc.wantLogSubstrs {
				if !strings.Contains(logBuf.String(), substr) {
					t.Errorf("expected log to contain %q, got:\n%s", substr, logBuf.String())
				}
			}
		})
	}
}

func TestRunAndOutputTestsFinalFailureUSBDiag(t *testing.T) {
	usbDiagCmd := []string{"/path/to/dmc", "usb-diag", "-nodename", "device-nodename", "-timeout", "5"}
	powerCycleCmd := []string{"/path/to/dmc", "set-power-state", "--nodename", "device-nodename", "--state", "cycle"}

	tests := []struct {
		name        string
		nodename    string
		dmcPath     string
		cancelCtx   bool
		numTests    int
		runTest     func(context.Context, testsharder.Test, io.Writer, io.Writer, string) (*runtests.TestDetails, error)
		reconnect   func(context.Context, testsharder.Test) error
		passFuchsia bool
		wantErr     bool
		wantCmds    [][]string
	}{
		{
			name:     "runs_usb_diag_on_last_test_failure",
			nodename: "device-nodename",
			dmcPath:  "/path/to/dmc",
			runTest: func(_ context.Context, test testsharder.Test, _, _ io.Writer, _ string) (*runtests.TestDetails, error) {
				return testResult(test, runtests.TestFailure), nil
			},
			wantCmds: [][]string{usbDiagCmd},
		},
		{
			name:     "runs_usb_diag_on_fatal_post_test_error",
			nodename: "device-nodename",
			dmcPath:  "/path/to/dmc",
			runTest: func(_ context.Context, test testsharder.Test, _, _ io.Writer, _ string) (*runtests.TestDetails, error) {
				return testResult(test, runtests.TestFailure), errors.New("fatal error")
			},
			wantErr:  true,
			wantCmds: [][]string{usbDiagCmd},
		},
		{
			name:     "skips_usb_diag_when_dmc_path_unset",
			nodename: "device-nodename",
			dmcPath:  "",
			runTest: func(_ context.Context, test testsharder.Test, _, _ io.Writer, _ string) (*runtests.TestDetails, error) {
				return testResult(test, runtests.TestFailure), nil
			},
		},
		{
			name:     "skips_usb_diag_for_emulator_nodename",
			nodename: targets.DefaultEmulatorNodename,
			dmcPath:  "/path/to/dmc",
			runTest: func(_ context.Context, test testsharder.Test, _, _ io.Writer, _ string) (*runtests.TestDetails, error) {
				return testResult(test, runtests.TestFailure), nil
			},
		},
		{
			name:     "skips_usb_diag_for_empty_nodename",
			nodename: "",
			dmcPath:  "/path/to/dmc",
			runTest: func(_ context.Context, test testsharder.Test, _, _ io.Writer, _ string) (*runtests.TestDetails, error) {
				return testResult(test, runtests.TestFailure), nil
			},
		},
		{
			name:        "resets_lastTestFailed_after_recovery_and_passing_test",
			nodename:    "device-nodename",
			dmcPath:     "/path/to/dmc",
			numTests:    2,
			passFuchsia: true,
			runTest: func(_ context.Context, test testsharder.Test, _, _ io.Writer, _ string) (*runtests.TestDetails, error) {
				if test.Name == "foo" {
					return testResult(test, runtests.TestFailure), nil
				}
				return testResult(test, runtests.TestSuccess), nil
			},
			reconnect: func(context.Context, testsharder.Test) error {
				return nil
			},
		},
		{
			name:      "skips_usb_diag_when_context_canceled",
			nodename:  "device-nodename",
			dmcPath:   "/path/to/dmc",
			cancelCtx: true,
			runTest: func(_ context.Context, test testsharder.Test, _, _ io.Writer, _ string) (*runtests.TestDetails, error) {
				return testResult(test, runtests.TestFailure), nil
			},
			wantErr: true,
		},
		{
			name:        "does_not_duplicate_usb_diag_when_runHealthCheck_fails",
			nodename:    "device-nodename",
			dmcPath:     "/path/to/dmc",
			numTests:    2,
			passFuchsia: true,
			runTest: func(_ context.Context, test testsharder.Test, _, _ io.Writer, _ string) (*runtests.TestDetails, error) {
				return testResult(test, runtests.TestFailure), nil
			},
			reconnect: func(context.Context, testsharder.Test) error {
				return errors.New("reconnect failed")
			},
			wantErr:  true,
			wantCmds: [][]string{usbDiagCmd, powerCycleCmd},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv(botanistconstants.NodenameEnvKey, tc.nodename)
			t.Setenv(constants.DMCPathEnvKey, tc.dmcPath)

			runner := &fakeCmdRunner{}
			oldNewRunner := newRunner
			t.Cleanup(func() { newRunner = oldNewRunner })
			newRunner = func(string, []string) cmdRunner { return runner }

			resultsDir := mkdtemp(t, "results")
			outputs, err := CreateTestOutputs(tap.NewProducer(io.Discard), resultsDir)
			if err != nil {
				t.Fatal(err)
			}
			ft := &fakeTester{
				runTest:   tc.runTest,
				reconnect: tc.reconnect,
			}
			var fuchsiaTester Tester
			if tc.passFuchsia || tc.reconnect != nil {
				fuchsiaTester = ft
			}

			testList := []testsharder.Test{
				{
					Test:         build.Test{Name: "foo", OS: "fuchsia", PackageURL: "fuchsia-pkg://foo/foo.cm"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				},
			}
			if tc.numTests == 2 {
				testList = append(testList, testsharder.Test{
					Test:         build.Test{Name: "bar", OS: "fuchsia", PackageURL: "fuchsia-pkg://foo/bar.cm"},
					RunAlgorithm: testsharder.StopOnFailure,
					Runs:         1,
				})
			}

			ctx, cancel := context.WithCancel(context.Background())
			if tc.cancelCtx {
				cancel()
			} else {
				defer cancel()
			}

			cleanup, err := runAndOutputTests(
				ctx,
				testList,
				func(testsharder.Test) (Tester, *[]runtests.DataSinkMap, error) {
					return ft, &[]runtests.DataSinkMap{}, nil
				},
				outputs,
				resultsDir,
				fuchsiaTester,
				nil,
				nil,
				botanist.Experiments{},
			)
			cleanup()
			if (err != nil) != tc.wantErr {
				t.Fatalf("runAndOutputTests() err = %v, wantErr = %v", err, tc.wantErr)
			}
			if diff := cmp.Diff(tc.wantCmds, runner.cmds); diff != "" {
				t.Errorf("Unexpected commands (-want +got):\n%s", diff)
			}
		})
	}

	t.Run("does_not_duplicate_usb_diag_when_last_test_triggers_exit_code_40", func(t *testing.T) {
		t.Setenv(botanistconstants.NodenameEnvKey, "device-nodename")
		t.Setenv(constants.DMCPathEnvKey, "/path/to/dmc")

		exit40Err := exec.Command("sh", "-c", "exit 40").Run()
		runner := &fakeCmdRunner{
			runErrs: []error{exit40Err, nil, nil},
		}
		oldNewRunner := newRunner
		t.Cleanup(func() { newRunner = oldNewRunner })
		newRunner = func(string, []string) cmdRunner { return runner }

		resultsDir := mkdtemp(t, "results")
		outputs, err := CreateTestOutputs(tap.NewProducer(io.Discard), resultsDir)
		if err != nil {
			t.Fatal(err)
		}
		st := &SubprocessTester{
			localOutputDir: resultsDir,
			testRuns:       make(map[string]subprocessTestRun),
		}
		tests := []testsharder.Test{
			{
				Test:         build.Test{Name: "foo", OS: "linux", Path: "path/to/foo"},
				RunAlgorithm: testsharder.StopOnFailure,
				Runs:         1,
			},
		}
		cleanup, err := runAndOutputTests(
			context.Background(),
			tests,
			func(testsharder.Test) (Tester, *[]runtests.DataSinkMap, error) {
				return st, &[]runtests.DataSinkMap{}, nil
			},
			outputs,
			resultsDir,
			nil,
			nil,
			nil,
			botanist.Experiments{},
		)
		cleanup()
		if err != nil {
			t.Fatalf("runAndOutputTests() = %v, want nil", err)
		}
		wantCmds := [][]string{
			{"./path/to/foo"},
			usbDiagCmd,
			powerCycleCmd,
		}
		if diff := cmp.Diff(wantCmds, runner.cmds); diff != "" {
			t.Errorf("Unexpected commands (-want +got):\n%s", diff)
		}
	})
}
