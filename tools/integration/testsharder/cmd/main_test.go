// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/google/go-cmp/cmp"

	"go.fuchsia.dev/fuchsia/tools/build"
	fintpb "go.fuchsia.dev/fuchsia/tools/integration/fint/proto"
	"go.fuchsia.dev/fuchsia/tools/integration/testsharder"
	"go.fuchsia.dev/fuchsia/tools/integration/testsharder/metadata"
	"go.fuchsia.dev/fuchsia/tools/integration/testsharder/proto"
	"go.fuchsia.dev/fuchsia/tools/lib/ffxutil"
	"go.fuchsia.dev/fuchsia/tools/lib/jsonutil"
	"go.fuchsia.dev/fuchsia/tools/lib/osmisc"
	"go.fuchsia.dev/fuchsia/tools/lib/productbundle"

	"google.golang.org/protobuf/types/known/durationpb"
)

var (
	updateGoldens = flag.Bool("update-goldens", false, "Whether to update goldens")
	goldensDir    = flag.String("goldens-dir", "testdata", "Directory containing goldens")
)

const testListPath = "fake-test-list.json"

type mockFFX struct {
	ffxutil.MockFFXInstance
}

func (m *mockFFX) GetPBArtifacts(ctx context.Context, pbPath, group string) ([]string, error) {
	return []string{"zbi"}, nil
}

type testCase struct {
	name          string
	flags         testsharderFlags
	params        *proto.Params
	testSpecs     []build.TestSpec
	testDurations []build.TestDuration
	testList      []build.TestListEntry
	modifiers     []testsharder.TestModifier
	packageRepos  []build.PackageRepo
	affectedTests []string
	checkoutFiles map[string]string
}

// TestExecute runs golden tests for the execute() function.
//
// To add a new test case:
//  1. Add an entry to the `testCases` slice here.
//  2. Run `tools/integration/testsharder/update_goldens.sh`. It generates the
//     new golden file and automatically adds it to goldens.bzl, so no BUILD
//     file edits are needed.
func TestExecute(t *testing.T) {
	// Clear pre-existing golden files to avoid leaving stale ones around.
	if *updateGoldens {
		files, err := filepath.Glob(filepath.Join(*goldensDir, "*.golden.json"))
		if err != nil {
			t.Fatal(err)
		}
		for _, f := range files {
			if err := os.Remove(f); err != nil {
				t.Fatal(err)
			}
		}
	}

	testCases := []testCase{
		{
			name: "no tests",
		},
		{
			name: "mixed device types",
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("foo"),
				hostTestSpec("bar"),
			},
		},
		{
			name: "disabled device types",
			params: &proto.Params{
				DisabledDeviceTypes: []string{"QEMU"},
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("foo", "AEMU", "QEMU"),
				hostTestSpec("bar"),
			},
		},
		{
			name: "allowed device types",
			flags: testsharderFlags{
				allowedDeviceTypes: []string{"QEMU", "NUC"},
			},
			params: &proto.Params{
				DisabledDeviceTypes: []string{"NUC"},
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("foo", "AEMU", "QEMU", "NUC"),
				hostTestSpec("bar"),
			},
		},
		{
			// Two tests whose dimensions differ only by some random dimension
			// ("other_dimension") should still be sharded separately.
			name: "arbitrary dimensions",
			params: &proto.Params{
				Pool: "other.pool",
			},
			testSpecs: []build.TestSpec{
				{
					Test: build.Test{
						Name:        "host_x64/foo.sh",
						Path:        "host_x64/foo.sh",
						OS:          "linux",
						CPU:         "x64",
						Label:       "//tools/other:foo(//build/toolchain/host_x64)",
						SourceLabel: "//tools/other:foo",
					},
					Envs: []build.Environment{
						{
							Dimensions: build.DimensionSet{
								"cpu":             "x64",
								"os":              "Linux",
								"other_dimension": "foo",
							},
						},
						{
							Dimensions: build.DimensionSet{
								"device_type": "AEMU",
							},
							Emulator: build.EmulatorInfo{
								Name:   "emu-min",
								Device: "min",
							},
						},
					},
				},
				{
					Test: build.Test{
						Name:        "host_x64/bar.sh",
						Path:        "host_x64/bar.sh",
						OS:          "linux",
						CPU:         "x64",
						Label:       "//tools/other:bar(//build/toolchain/host_x64)",
						SourceLabel: "//tools/other:bar",
					},
					Envs: []build.Environment{
						{
							Dimensions: build.DimensionSet{
								"cpu":             "x64",
								"os":              "Linux",
								"other_dimension": "bar",
							},
						},
						{
							Dimensions: build.DimensionSet{
								"device_type": "AEMU",
							},
							Emulator: build.EmulatorInfo{
								Name:   "emu-min-tcg",
								Device: "min",
								Accel:  "none",
							},
						},
					},
				},
			},
		},
		{
			name: "multiply",
			params: &proto.Params{
				TargetDuration: durationpb.New(5 * time.Second),
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("foo"),
				fuchsiaTestSpec("bar"),
			},
			modifiers: []testsharder.TestModifier{
				{
					Name:      "foo",
					TotalRuns: 50,
				},
				{
					Name: "bar",
				},
			},
			testDurations: []build.TestDuration{
				{
					Name:           "*",
					MedianDuration: time.Millisecond,
				},
			},
		},
		{
			name: "affected tests",
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("affected-hermetic"),
				fuchsiaTestSpec("not-affected"),
			},
			testList: []build.TestListEntry{
				testListEntry("affected-hermetic", true),
				testListEntry("not-affected", false),
			},
			affectedTests: []string{
				packageURL("affected-hermetic"),
			},
		},
		{
			name: "affected nonhermetic tests",
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("affected-nonhermetic"),
				fuchsiaTestSpec("not-affected"),
			},
			affectedTests: []string{
				packageURL("affected-nonhermetic"),
			},
		},
		{
			name: "target test count",
			params: &proto.Params{
				TargetTestCount: 2,
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("foo1"),
				fuchsiaTestSpec("foo2"),
				fuchsiaTestSpec("foo3"),
				fuchsiaTestSpec("foo4"),
			},
		},
		{
			name: "sharding by time",
			params: &proto.Params{
				TargetDuration: durationpb.New(4 * time.Minute),
				PerTestTimeout: durationpb.New(10 * time.Minute),
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("slow"),
				fuchsiaTestSpec("fast1"),
				fuchsiaTestSpec("fast2"),
				fuchsiaTestSpec("fast3"),
			},
			testDurations: []build.TestDuration{
				{
					Name:           "*",
					MedianDuration: 2 * time.Second,
				},
				{
					Name:           packageURL("slow"),
					MedianDuration: 5 * time.Minute,
				},
			},
		},
		{
			name: "max shards per env",
			flags: testsharderFlags{
				skipUnaffected: true,
			},
			params: &proto.Params{
				// Given expected test durations of 4 minutes for each test it's
				// impossible to satisfy both the target shard duration and the
				// max shards per environment, so the target shard duration
				// should effectively be ignored.
				TargetDuration:  durationpb.New(5 * time.Minute),
				MaxShardsPerEnv: 2,
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("affected1"),
				fuchsiaTestSpec("affected2"),
				fuchsiaTestSpec("affected3"),
				fuchsiaTestSpec("affected4"),
				fuchsiaTestSpec("unaffected1"),
				fuchsiaTestSpec("unaffected2"),
				fuchsiaTestSpec("nonhermetic1"),
				fuchsiaTestSpec("nonhermetic2"),
			},
			testDurations: []build.TestDuration{
				{
					Name:           "*",
					MedianDuration: 4 * time.Minute,
				},
			},
			affectedTests: []string{
				packageURL("affected1"),
				packageURL("affected2"),
				packageURL("affected3"),
				packageURL("affected4"),
			},
			testList: []build.TestListEntry{
				testListEntry("affected1", true),
				testListEntry("affected2", true),
				testListEntry("affected3", true),
				testListEntry("affected4", true),
				testListEntry("unaffected1", true),
				testListEntry("unaffected2", true),
				testListEntry("nonhermetic1", false),
				testListEntry("nonhermetic2", false),
			},
		},
		{
			name: "hermetic deps",
			params: &proto.Params{
				HermeticDeps: true,
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("foo"),
				fuchsiaTestSpec("bar"),
				fuchsiaTestSpec("baz"),
			},
			packageRepos: []build.PackageRepo{
				{
					Path:    "pkg_repo1",
					Blobs:   filepath.Join("pkg_repo1", "blobs"),
					Targets: filepath.Join("pkg_repo1", "targets.json"),
				},
			},
		},
		{
			name: "multiply affected test",
			params: &proto.Params{
				AffectedTestsMultiplyThreshold: 3,
				TargetDuration:                 durationpb.New(2 * time.Minute),
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("multiplied-affected-test"),
				fuchsiaTestSpec("affected-test"),
				fuchsiaTestSpec("unaffected-test"),
			},
			testDurations: []build.TestDuration{
				{
					Name:           "*",
					MedianDuration: time.Second,
				},
			},
			affectedTests: []string{
				packageURL("multiplied-affected-test"),
				packageURL("affected-test"),
			},
			modifiers: []testsharder.TestModifier{
				{
					Name:      "multiplied-affected-test",
					TotalRuns: 100,
				},
			},
		},
		{
			name: "multiply affected tests with large number of runs",
			params: &proto.Params{
				AffectedTestsMultiplyThreshold: 3,
				TargetDuration:                 durationpb.New(5 * time.Minute),
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("affected-test1"),
				fuchsiaTestSpec("affected-test2"),
				fuchsiaTestSpec("affected-test3"),
			},
			testDurations: []build.TestDuration{
				{
					Name: "*",
					// Test duration is very short relative to the target shard
					// duration, so the tests should get multiplied many times.
					MedianDuration: time.Millisecond,
				},
			},
			affectedTests: []string{
				packageURL("affected-test1"),
				packageURL("affected-test2"),
				packageURL("affected-test3"),
			},
		},
		{
			name: "test list with tags",
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("hermetic-test"),
				fuchsiaTestSpec("nonhermetic-test"),
			},
			testList: []build.TestListEntry{
				testListEntry("hermetic-test", true),
				testListEntry("nonhermetic-test", false),
			},
		},
		{
			name: "skip unaffected tests",
			flags: testsharderFlags{
				skipUnaffected: true,
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("affected-hermetic-test"),
				fuchsiaTestSpec("unaffected-hermetic-test"),
				fuchsiaTestSpec("affected-nonhermetic-test"),
				fuchsiaTestSpec("unaffected-nonhermetic-test"),
			},
			testList: []build.TestListEntry{
				testListEntry("affected-hermetic-test", true),
				testListEntry("unaffected-hermetic-test", true),
				testListEntry("affected-nonhermetic-test", false),
				testListEntry("unaffected-nonhermetic-test", false),
			},
			affectedTests: []string{
				fuchsiaTestSpec("affected-hermetic-test").Name,
				fuchsiaTestSpec("affected-nonhermetic-test").Name,
			},
		},
		{
			name: "run all tests if no affected tests",
			flags: testsharderFlags{
				skipUnaffected: true,
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("affected-hermetic-test"),
				fuchsiaTestSpec("unaffected-hermetic-test"),
				fuchsiaTestSpec("affected-nonhermetic-test"),
				fuchsiaTestSpec("unaffected-nonhermetic-test"),
			},
			testList: []build.TestListEntry{
				testListEntry("affected-hermetic-test", true),
				testListEntry("unaffected-hermetic-test", true),
				testListEntry("affected-nonhermetic-test", false),
				testListEntry("unaffected-nonhermetic-test", false),
			},
		},
		{
			name: "run all tests if empty affected tests",
			flags: testsharderFlags{
				skipUnaffected: true,
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("affected-hermetic-test"),
				fuchsiaTestSpec("unaffected-hermetic-test"),
				fuchsiaTestSpec("affected-nonhermetic-test"),
				fuchsiaTestSpec("unaffected-nonhermetic-test"),
			},
			testList: []build.TestListEntry{
				testListEntry("affected-hermetic-test", true),
				testListEntry("unaffected-hermetic-test", true),
				testListEntry("affected-nonhermetic-test", false),
				testListEntry("unaffected-nonhermetic-test", false),
			},
			affectedTests: []string{""},
		},
		{
			name: "run all tests if no affected and affected only",
			flags: testsharderFlags{
				affectedOnly:   true,
				skipUnaffected: true,
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("affected-hermetic-test"),
				fuchsiaTestSpec("unaffected-hermetic-test"),
				fuchsiaTestSpec("affected-nonhermetic-test"),
				fuchsiaTestSpec("unaffected-nonhermetic-test"),
			},
			testList: []build.TestListEntry{
				testListEntry("affected-hermetic-test", true),
				testListEntry("unaffected-hermetic-test", true),
				testListEntry("affected-nonhermetic-test", false),
				testListEntry("unaffected-nonhermetic-test", false),
			},
		},
		{
			name: "multiply unaffected hermetic tests",
			flags: testsharderFlags{
				skipUnaffected: true,
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("unaffected-hermetic-test"),
				fuchsiaTestSpec("affected-nonhermetic-test"),
				fuchsiaTestSpec("unaffected-hermetic-multiplied-test"),
			},
			testList: []build.TestListEntry{
				testListEntry("unaffected-hermetic-test", true),
				testListEntry("affected-nonhermetic-test", false),
				testListEntry("unaffected-hermetic-multiplied-test", true),
			},
			affectedTests: []string{
				fuchsiaTestSpec("affected-nonhermetic-test").Name,
			},
			modifiers: []testsharder.TestModifier{
				{
					Name:      "unaffected-hermetic-multiplied-test",
					TotalRuns: 100,
				},
			},
		},
		{
			name: "boot test with modifiers",
			params: &proto.Params{
				TargetDuration: durationpb.New(5 * time.Second),
			},
			testSpecs: []build.TestSpec{
				bootTestSpec("boot-test"),
				bootTestSpec("another-boot-test"),
			},
			modifiers: []testsharder.TestModifier{
				{
					Name:        "*",
					TotalRuns:   -1,
					MaxAttempts: 1,
				},
			},
			testList: []build.TestListEntry{
				testListEntry("boot-test", true),
				testListEntry("another-boot-test", true),
			},
		},
		{
			name: "various modifiers",
			params: &proto.Params{
				TargetDuration: durationpb.New(5 * time.Second),
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("foo"),
				fuchsiaTestSpec("bar"),
				fuchsiaTestSpec("baz"),
			},
			modifiers: []testsharder.TestModifier{
				// default modifier
				{
					Name:        "*",
					TotalRuns:   -1,
					MaxAttempts: 2,
				},
				// multiplier
				{
					Name:        "foo",
					MaxAttempts: 1,
				},
				// change maxAttempts (but multiplier takes precedence)
				{
					Name:        "foo",
					TotalRuns:   -1,
					MaxAttempts: 1,
				},
				// change maxAttempts, set affected
				{
					Name:        "bar",
					Affected:    true,
					TotalRuns:   -1,
					MaxAttempts: 1,
				},
			},
			testList: []build.TestListEntry{
				testListEntry("foo", false),
				testListEntry("bar", true),
				testListEntry("baz", false),
			},
			testDurations: []build.TestDuration{
				{
					Name:           "*",
					MedianDuration: time.Millisecond,
				},
			},
		},
		{
			name: "deps file",
			flags: testsharderFlags{
				depsFile: "deps-file.json",
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("foo"),
				fuchsiaTestSpec("bar"),
				fuchsiaTestSpec("baz"),
			},
		},
		{
			// Tests marked as `isolated` should be given their own shards even
			// if it ends up exceeding max_shards_per_env, since `isolated`
			// indicates that the test may be incorrect (or cause incorrectness
			// in later tests) if it shares a shard.
			name: "isolated tests",
			testSpecs: []build.TestSpec{
				isolated(fuchsiaTestSpec("foo")),
				isolated(fuchsiaTestSpec("bar")),
				isolated(fuchsiaTestSpec("baz")),
			},
			params: &proto.Params{
				MaxShardsPerEnv: 1,
			},
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			got, outputFile := runTestsharder(t, tc)

			goldenBasename := strings.ReplaceAll(tc.name, " ", "_") + ".golden.json"
			goldenFile := filepath.Join(*goldensDir, goldenBasename)

			if *updateGoldens {
				if err := osmisc.CopyFile(outputFile, goldenFile); err != nil {
					t.Fatal(err)
				}
				return
			}

			want := readShards(t, goldenFile)
			if diff := cmp.Diff(want, got, cmp.FilterValues(func(s1, s2 fintpb.SetArtifacts_Metadata) bool {
				return true
			}, cmp.Ignore())); diff != "" {
				t.Errorf("%s", strings.Join([]string{
					"Golden file mismatch!",
					"To fix, run `tools/integration/testsharder/update_goldens.sh",
					diff,
				}, "\n"))
			}
		})
	}
}

// runTestsharder sets up the test environment for a testCase, executes
// testsharder, and returns the resulting shards and output file path.
func runTestsharder(t *testing.T, tc testCase) ([]testsharder.Shard, string) {
	t.Helper()
	outputFile, err := executeTestCase(t, tc)
	if err != nil {
		t.Fatal(err)
	}
	return readShards(t, outputFile), outputFile
}

func executeTestCase(t *testing.T, tc testCase) (string, error) {
	t.Helper()
	if tc.params == nil {
		tc.params = &proto.Params{}
	}

	// testsharder assumes the build dir is two subdirectories down from the checkout root.
	tc.flags.checkoutDir = t.TempDir()
	tc.flags.buildDir = filepath.Join(tc.flags.checkoutDir, "out", "temp")
	if tc.flags.depsFile != "" {
		tc.flags.depsFile = filepath.Join(t.TempDir(), tc.flags.depsFile)
		// When using depsFile, the outputFile must be within the checkoutDir.
		tc.flags.outputFile = filepath.Join(tc.flags.checkoutDir, "output.json")
	} else {
		tc.flags.outputFile = filepath.Join(t.TempDir(), "output.json")
	}

	for rel, contents := range tc.checkoutFiles {
		abs := filepath.Join(tc.flags.checkoutDir, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(abs), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(abs, []byte(contents), 0o600); err != nil {
			t.Fatal(err)
		}
	}

	tc.params.ProductBundleName = "core.x64"
	tc.params.Pave = true
	if len(tc.modifiers) > 0 {
		tc.flags.modifiersPath = writeTempJSONFile(t, tc.modifiers)
	}
	if len(tc.affectedTests) > 0 {
		// Add a newline to the end of the file to test that it still calculates the
		// correct number of affected tests even with extra whitespace.
		tc.flags.affectedTestsPath = writeTempFile(t, strings.Join(tc.affectedTests, "\n")+"\n")
	}
	if err := os.MkdirAll(tc.flags.buildDir, os.ModePerm); err != nil {
		t.Fatal(err)
	}
	// Write test-list.json.
	if err := jsonutil.WriteToFile(
		filepath.Join(tc.flags.buildDir, testListPath),
		build.TestList{Data: tc.testList, SchemaID: "experimental"},
	); err != nil {
		t.Fatal(err)
	}
	origGetHostPlatform := getHostPlatform
	origGetFFX := testsharder.GetFFX
	defer func() {
		getHostPlatform = origGetHostPlatform
		testsharder.GetFFX = origGetFFX
	}()
	getHostPlatform = func() (string, error) {
		return "linux-x64", nil
	}
	testsharder.GetFFX = func(ctx context.Context, ffxPath, outputsDir string) (testsharder.FFXInterface, error) {
		return &mockFFX{}, nil
	}
	writeDeps(t, tc.flags.buildDir, tc.testSpecs)
	for _, repo := range tc.packageRepos {
		if err := os.MkdirAll(filepath.Join(tc.flags.buildDir, repo.Path), 0o700); err != nil {
			t.Fatal(err)
		}
	}

	m := &fakeModules{
		testSpecs:           tc.testSpecs,
		testDurations:       tc.testDurations,
		packageRepositories: tc.packageRepos,
		productBundles: []build.ProductBundle{
			{Name: "core.x64", Path: "product_bundle"},
			{Name: "boot-test_product_bundle", Path: "boot-test_product_bundle"},
		},
	}
	if err := execute(context.Background(), tc.flags, tc.params, m); err != nil {
		return "", err
	}

	return tc.flags.outputFile, nil
}

func TestOwnershipMetadataOnActiveAndSkippedShards(t *testing.T) {
	withSourceLabel := func(spec build.TestSpec, label string) build.TestSpec {
		spec.Test.SourceLabel = label
		return spec
	}
	tc := testCase{
		flags: testsharderFlags{
			skipUnaffected: true,
		},
		testSpecs: []build.TestSpec{
			withSourceLabel(fuchsiaTestSpec("affected_test"), "//src/something:affected_test"),
			withSourceLabel(fuchsiaTestSpec("skipped_test"), "//src/something:skipped_test"),
			withSourceLabel(hostTestSpec("host_test"), "//tools/other:host_test"),
		},
		testList: []build.TestListEntry{
			testListEntry("affected_test", true),
			testListEntry("skipped_test", true),
		},
		affectedTests: []string{packageURL("affected_test")},
		checkoutFiles: map[string]string{
			"OWNERS":                           "global@google.com\n",
			"src/OWNERS":                       "ancestor@google.com\n",
			"src/umbrella/OWNERS":              "umbrella@google.com\n",
			"src/something/OWNERS":             "primary@google.com # inline comment\ninclude /src/umbrella/OWNERS\n",
			"src/something/METADATA.textproto": "trackers: { issue_tracker: { component_id: 1478143 } }\n",
			"tools/team/OWNERS":                "infra@google.com\n",
			"tools/other/OWNERS":               "file: /tools/team/OWNERS\n",
			"tools/other/METADATA.textproto":   "trackers: { issue_tracker: { component_id: 654321 } }\n",
		},
	}

	shards, _ := runTestsharder(t, tc)

	gotMetadata := make(map[string]metadata.TestMetadata)
	gotSummaryIfSkipped := make(map[string]metadata.TestMetadata)
	gotSkippedSummary := make(map[string]metadata.TestMetadata)
	for i := range shards {
		shard := &shards[i]
		for _, test := range shard.Tests {
			gotMetadata[test.Name] = test.Metadata
		}
		for _, result := range shard.SummaryIfSkipped.Tests {
			gotSummaryIfSkipped[result.Name] = result.Metadata
		}
		for _, result := range shard.Summary.Tests {
			gotSkippedSummary[result.Name] = result.Metadata
		}
	}

	wantMetadata := map[string]metadata.TestMetadata{
		packageURL("affected_test"): {
			Owners:      []string{"primary@google.com"},
			ComponentID: 1478143,
		},
		packageURL("skipped_test"): {
			Owners:      []string{"primary@google.com"},
			ComponentID: 1478143,
		},
		"host_x64/host_test": {
			Owners:      []string{"infra@google.com"},
			ComponentID: 654321,
		},
	}
	if diff := cmp.Diff(wantMetadata, gotMetadata); diff != "" {
		t.Errorf("execute() shard test metadata diff (-want +got):\n%s", diff)
	}
	if diff := cmp.Diff(wantMetadata, gotSummaryIfSkipped); diff != "" {
		t.Errorf("execute() summary_if_skipped metadata diff (-want +got):\n%s", diff)
	}

	wantSkipped := map[string]metadata.TestMetadata{
		packageURL("skipped_test"): {
			Owners:      []string{"primary@google.com"},
			ComponentID: 1478143,
		},
	}
	if diff := cmp.Diff(wantSkipped, gotSkippedSummary); diff != "" {
		t.Errorf("execute() skipped shard summary metadata diff (-want +got):\n%s", diff)
	}
}

func TestExecute_ErrorsOnMissingSourceLabel(t *testing.T) {
	spec := fuchsiaTestSpec("test1")
	spec.Test.SourceLabel = ""
	tc := testCase{
		testSpecs: []build.TestSpec{spec},
	}
	if _, err := executeTestCase(t, tc); err == nil {
		t.Errorf("executeTestCase(empty SourceLabel) = nil error, want non-nil error")
	}
}

func TestPreserveTestOrder(t *testing.T) {
	// Regression test for https://fxbug.dev/579930542 to check that we
	// don't get a shard timeout of zero when using "-preserve-order".
	tc := testCase{
		flags: testsharderFlags{
			preserveTestOrder: true,
			affectedOnly:      true,
			skipUnaffected:    true,
		},
		params: &proto.Params{
			TargetDuration: durationpb.New(30 * time.Minute),
		},
		testSpecs: []build.TestSpec{
			fuchsiaTestSpec("test1"),
			fuchsiaTestSpec("test2"),
			fuchsiaTestSpec("test3"),
		},
		modifiers: []testsharder.TestModifier{
			{
				Name:        packageURL("test2"),
				TotalRuns:   -1,
				MaxAttempts: 1,
				Affected:    true,
			},
			{
				Name:        packageURL("test1"),
				TotalRuns:   -1,
				MaxAttempts: 1,
				Affected:    true,
			},
		},
	}

	shards, _ := runTestsharder(t, tc)

	if len(shards) != 1 {
		t.Fatalf("expected 1 shard, got %d", len(shards))
	}

	// Verify that the tests ran in the order specified by the modifiers.
	var gotTests []string
	for _, test := range shards[0].Tests {
		gotTests = append(gotTests, test.Name)
	}
	expectedTests := []string{packageURL("test2"), packageURL("test1")}
	if diff := cmp.Diff(expectedTests, gotTests); diff != "" {
		t.Errorf("shards[0].Tests mismatch (-want +got):\n%s", diff)
	}

	// We expect a timeout of 604 seconds computed by computeShardTimeout:
	// - Shard overhead: 10 minutes (600s)
	// - Per-test overhead: 1s * perTestMultiplier (2) = 2s per test; for 2 tests = 4s
	// - Expected test durations: 0s (no durations specified in testSpecs/testDurations)
	// - Test timeout overhead: 0s (no per-test timeout specified)
	// - Target startup duration: 0s (AEMU emulator target)
	// - Shard bootup timeout: 0s
	// Total = 600s + 4s = 604s.
	const expectedTimeoutSecs = 604
	if got := shards[0].TimeoutSecs; got != expectedTimeoutSecs {
		t.Errorf("shards[0].TimeoutSecs = %d, want %d", got, expectedTimeoutSecs)
	}
}

func TestRandomizeTestOrder(t *testing.T) {
	runWithSeed := func(seed uint64) []string {
		tc := testCase{
			flags: testsharderFlags{
				randomOrderInShardsSeed: seed,
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("test1"),
				fuchsiaTestSpec("test2"),
				fuchsiaTestSpec("test3"),
				fuchsiaTestSpec("test4"),
			},
		}
		shards, _ := runTestsharder(t, tc)
		if len(shards) != 1 {
			t.Fatalf("expected 1 shard, got %d", len(shards))
		}
		var names []string
		for _, test := range shards[0].Tests {
			names = append(names, test.Name)
		}
		return names
	}

	const seed1 = 12345
	const seed2 = 54321

	order1 := runWithSeed(seed1)
	order2 := runWithSeed(seed2)

	if diff := cmp.Diff(order1, order2); diff == "" {
		t.Fatalf("expected seeds %d and %d to produce different orderings, but both produced: %v", seed1, seed2, order1)
	}

	// Assert the specific orderings produced by each seed.
	expectedOrder1 := []string{
		packageURL("test4"),
		packageURL("test2"),
		packageURL("test1"),
		packageURL("test3"),
	}
	if diff := cmp.Diff(expectedOrder1, order1); diff != "" {
		t.Errorf("order for seed %d mismatch (-want +got):\n%s", seed1, diff)
	}

	expectedOrder2 := []string{
		packageURL("test2"),
		packageURL("test3"),
		packageURL("test4"),
		packageURL("test1"),
	}
	if diff := cmp.Diff(expectedOrder2, order2); diff != "" {
		t.Errorf("order for seed %d mismatch (-want +got):\n%s", seed2, diff)
	}
}

func TestRandomizeTestOrderWithOrderSensitive(t *testing.T) {
	runWithSeed := func(seed uint64, setParams bool) []string {
		specFixed1 := fuchsiaTestSpec("TestE_fixed_order_1")
		specFixed1.Test.OrderSensitive = true
		specFixed2 := fuchsiaTestSpec("TestF_fixed_order_2")
		specFixed2.Test.OrderSensitive = true
		tc := testCase{
			flags: testsharderFlags{
				randomOrderInShardsSeed: seed,
			},
			testSpecs: []build.TestSpec{
				fuchsiaTestSpec("TestA_random_order_1"),
				fuchsiaTestSpec("TestB_random_order_2"),
				fuchsiaTestSpec("TestC_random_order_3"),
				fuchsiaTestSpec("TestD_random_order_4"),
				specFixed1,
				specFixed2,
			},
		}
		if setParams {
			// Setting TargetDuration triggers shardByTime() which sorts tests
			// within subshards so that OrderSensitive tests are placed first.
			tc.params = &proto.Params{
				TargetDuration:  durationpb.New(30 * time.Minute),
				MaxShardsPerEnv: 1,
			}
		}
		shards, _ := runTestsharder(t, tc)
		if len(shards) != 1 {
			t.Fatalf("expected 1 shard, got %d", len(shards))
		}
		var names []string
		for _, test := range shards[0].Tests {
			names = append(names, test.Name)
		}
		return names
	}

	const seed1 = 12345
	const seed2 = 54321

	// Without params and with seed 0, neither shardByTime() nor
	// RandomizeTestOrder() runs. MakeShards() places OrderSensitive tests
	// first and sorts each group alphabetically.
	order0WithoutParams := runWithSeed(0, false)
	expectedOrder0WithoutParams := []string{
		packageURL("TestE_fixed_order_1"),
		packageURL("TestF_fixed_order_2"),
		packageURL("TestA_random_order_1"),
		packageURL("TestB_random_order_2"),
		packageURL("TestC_random_order_3"),
		packageURL("TestD_random_order_4"),
	}
	if diff := cmp.Diff(expectedOrder0WithoutParams, order0WithoutParams); diff != "" {
		t.Errorf("order for seed 0 without params mismatch (-want +got):\n%s", diff)
	}

	// With params set, shardByTime() places OrderSensitive tests first, sorted
	// by hash of test name.
	order0WithParams := runWithSeed(0, true)
	expectedOrder0WithParams := []string{
		packageURL("TestF_fixed_order_2"),
		packageURL("TestE_fixed_order_1"),
		packageURL("TestA_random_order_1"),
		packageURL("TestD_random_order_4"),
		packageURL("TestB_random_order_2"),
		packageURL("TestC_random_order_3"),
	}
	if diff := cmp.Diff(expectedOrder0WithParams, order0WithParams); diff != "" {
		t.Errorf("order for seed 0 with params mismatch (-want +got):\n%s", diff)
	}

	// RandomizeTestOrder() keeps OrderSensitive tests first in the shard and
	// shuffles the remaining tests based on the seed.
	order1 := runWithSeed(seed1, true)
	order2 := runWithSeed(seed2, true)

	if diff := cmp.Diff(order1, order2); diff == "" {
		t.Fatalf("expected seeds %d and %d to produce different orderings, but both produced: %v", seed1, seed2, order1)
	}

	expectedOrder1 := []string{
		packageURL("TestF_fixed_order_2"),
		packageURL("TestE_fixed_order_1"),
		packageURL("TestC_random_order_3"),
		packageURL("TestD_random_order_4"),
		packageURL("TestA_random_order_1"),
		packageURL("TestB_random_order_2"),
	}
	if diff := cmp.Diff(expectedOrder1, order1); diff != "" {
		t.Errorf("order for seed %d mismatch (-want +got):\n%s", seed1, diff)
	}

	expectedOrder2 := []string{
		packageURL("TestF_fixed_order_2"),
		packageURL("TestE_fixed_order_1"),
		packageURL("TestD_random_order_4"),
		packageURL("TestB_random_order_2"),
		packageURL("TestC_random_order_3"),
		packageURL("TestA_random_order_1"),
	}
	if diff := cmp.Diff(expectedOrder2, order2); diff != "" {
		t.Errorf("order for seed %d mismatch (-want +got):\n%s", seed2, diff)
	}
}

func TestPerfShards(t *testing.T) {
	// A default modifier like the one the recipes pass, which allows up to 3
	// attempts per test within a shard.
	defaultModifier := testsharder.TestModifier{Name: "*", TotalRuns: -1, MaxAttempts: 3}

	type testInfo struct {
		Shard  string
		IsPerf bool
		Runs   int
	}
	// Runs testsharder and returns where each test ended up.
	run := func(t *testing.T, tc testCase) map[string]testInfo {
		t.Helper()
		shards, _ := runTestsharder(t, tc)
		got := map[string]testInfo{}
		for _, s := range shards {
			for _, test := range s.Tests {
				got[test.Name] = testInfo{Shard: s.Name, IsPerf: s.IsPerf, Runs: test.Runs}
			}
		}
		return got
	}

	perfTest := hostTestSpec("perf_test")
	perfTest.ProducesPerfResults = true
	otherTest := hostTestSpec("other_test")
	testSpecs := []build.TestSpec{perfTest, otherTest}

	// The name of the shard that the non-perf test is put in.
	shardName := run(t, testCase{testSpecs: testSpecs})[otherTest.Name].Shard
	perfShardName := testsharder.PerfShardPrefix + shardName

	t.Run("separate perf shards", func(t *testing.T) {
		got := run(t, testCase{
			testSpecs: testSpecs,
			modifiers: []testsharder.TestModifier{defaultModifier},
		})
		// The perf test is run only once within its shard.
		want := map[string]testInfo{
			perfTest.Name:  {Shard: perfShardName, IsPerf: true, Runs: 1},
			otherTest.Name: {Shard: shardName, Runs: 3},
		}
		if diff := cmp.Diff(got, want); diff != "" {
			t.Errorf("mismatch (-got +want):\n%s", diff)
		}
	})

	t.Run("multiplied perf test is in multiplied perf shard", func(t *testing.T) {
		got := run(t, testCase{
			testSpecs: testSpecs,
			modifiers: []testsharder.TestModifier{
				defaultModifier,
				{Name: perfTest.Name, TotalRuns: 5},
			},
		})
		// The multiplied perf test is in a multiplied perf shard.
		want := map[string]testInfo{
			perfTest.Name:  {Shard: testsharder.MultipliedShardPrefix + perfShardName, IsPerf: true, Runs: 5},
			otherTest.Name: {Shard: shardName, Runs: 3},
		}
		if diff := cmp.Diff(got, want); diff != "" {
			t.Errorf("mismatch (-got +want):\n%s", diff)
		}
	})

	t.Run("affected hermetic perf test goes in affected perf shard", func(t *testing.T) {
		tc := testCase{
			testSpecs: testSpecs,
			testList: []build.TestListEntry{
				{Name: perfTest.Name, Tags: []build.TestTag{{Key: "hermetic", Value: "true"}}},
			},
			affectedTests: []string{perfTest.Name},
		}
		want := map[string]testInfo{
			perfTest.Name:  {Shard: testsharder.AffectedShardPrefix + perfShardName, IsPerf: true, Runs: 1},
			otherTest.Name: {Shard: shardName, Runs: 1},
		}
		if diff := cmp.Diff(run(t, tc), want); diff != "" {
			t.Errorf("mismatch (-got +want):\n%s", diff)
		}
	})

	t.Run("affected perf test is run only once", func(t *testing.T) {
		got := run(t, testCase{
			flags:         testsharderFlags{affectedTestsMaxAttempts: 3},
			testSpecs:     testSpecs,
			affectedTests: []string{perfTest.Name, otherTest.Name},
		})
		want := map[string]testInfo{
			perfTest.Name:  {Shard: perfShardName, IsPerf: true, Runs: 1},
			otherTest.Name: {Shard: shardName, Runs: 3},
		}
		if diff := cmp.Diff(got, want); diff != "" {
			t.Errorf("mismatch (-got +want):\n%s", diff)
		}
	})

	t.Run("affected multiplied perf test is in affected perf shard", func(t *testing.T) {
		got := run(t, testCase{
			params:        &proto.Params{AffectedTestsMultiplyThreshold: 5, TargetTestCount: 5},
			testSpecs:     testSpecs,
			affectedTests: []string{perfTest.Name},
		})
		// The test isn't hermetic, so it's only in an "affected:" shard
		// because it was multiplied. Unlike isolated tests, its multiplied
		// runs are all in the same shard.
		want := map[string]testInfo{
			perfTest.Name:  {Shard: testsharder.AffectedShardPrefix + perfShardName, IsPerf: true, Runs: 5},
			otherTest.Name: {Shard: shardName, Runs: 1},
		}
		if diff := cmp.Diff(got, want); diff != "" {
			t.Errorf("mismatch (-got +want):\n%s", diff)
		}
	})

	t.Run("not applied with preserve order", func(t *testing.T) {
		got := run(t, testCase{
			flags:     testsharderFlags{affectedOnly: true, skipUnaffected: true, preserveTestOrder: true},
			testSpecs: testSpecs,
			modifiers: []testsharder.TestModifier{
				{Name: perfTest.Name, TotalRuns: -1, Affected: true},
				{Name: otherTest.Name, TotalRuns: -1, Affected: true},
			},
		})
		// Both tests are put in the same non-perf shard.
		want := map[string]testInfo{
			perfTest.Name:  {Shard: shardName, Runs: 1},
			otherTest.Name: {Shard: shardName, Runs: 1},
		}
		if diff := cmp.Diff(got, want); diff != "" {
			t.Errorf("mismatch (-got +want):\n%s", diff)
		}
	})

	t.Run("affected only", func(t *testing.T) {
		affectedPerfTest := hostTestSpec("affected_perf_test")
		affectedPerfTest.ProducesPerfResults = true
		got := run(t, testCase{
			flags:         testsharderFlags{affectedOnly: true, skipUnaffected: true},
			testSpecs:     append([]build.TestSpec{affectedPerfTest}, testSpecs...),
			affectedTests: []string{affectedPerfTest.Name},
		})
		// Only the affected perf test is run.
		want := map[string]testInfo{
			affectedPerfTest.Name: {Shard: perfShardName, IsPerf: true, Runs: 1},
		}
		if diff := cmp.Diff(got, want); diff != "" {
			t.Errorf("mismatch (-got +want):\n%s", diff)
		}
	})
}

func defaultProductBundleJSON(t *testing.T, overrides productbundle.ProductBundle) string {
	t.Helper()
	if overrides.Version == "" {
		overrides.Version = "2"
	}
	if overrides.ProductVersion == "" {
		overrides.ProductVersion = "1.0.0"
	}
	if overrides.SdkVersion == "" {
		overrides.SdkVersion = "1.0.0"
	}
	if overrides.Partitions.HardwareRevision == "" {
		overrides.Partitions = productbundle.PartitionsConfig{
			HardwareRevision: "x64",
			BootloaderPartitions: []productbundle.BootloaderPartition{
				{Type: "esp", Name: "fuchsia-esp", Image: "partitions/fuchsia.esp.blk"},
			},
		}
	}
	if overrides.SystemR == nil {
		overrides.SystemR = []productbundle.SystemImage{
			{Type: "zbi", Name: "zircon-r", Path: "system_r/zedboot.zbi"},
			{Type: "vbmeta", Name: "zircon-r", Path: "system_r/zedboot.vbmeta"},
		}
	}
	raw, err := json.Marshal(overrides)
	if err != nil {
		t.Fatalf("failed to marshal product bundle: %v", err)
	}
	return string(raw)
}

func TestGCEStaticBootloaderDeps(t *testing.T) {
	corePB := defaultProductBundleJSON(t, productbundle.ProductBundle{
		ProductName: "core.x64",
		SystemA: []productbundle.SystemImage{
			{Type: "zbi", Name: "zircon-a", Path: "system_a/fuchsia.zbi"},
			{Type: "vbmeta", Name: "zircon-a", Path: "system_a/fuchsia.vbmeta"},
			{Type: "blk", Name: "fxfs.fastboot", Path: "system_a/fxfs.sparse.blk"},
			{Type: "blk", Name: "fvm.fastboot", Path: "system_a/fvm.fastboot.blk"},
			{Type: "kernel", Name: "qemu-kernel", Path: "system_a/qemu-kernel.bin"},
		},
	})
	bringupPB := defaultProductBundleJSON(t, productbundle.ProductBundle{
		ProductName: "boot-test_product_bundle",
		SystemA: []productbundle.SystemImage{
			{Type: "zbi", Name: "zircon-a", Path: "system_a/bringup.zbi"},
		},
	})

	coreSpec := fuchsiaTestSpec("core_gce_test", "GCE")
	bringupSpec := fuchsiaTestSpec("bringup_gce_test", "GCE")
	bringupSpec.ProductBundle = "boot-test_product_bundle"

	checkoutFiles := map[string]string{
		"out/temp/product_bundle/product_bundle.json":           corePB,
		"out/temp/boot-test_product_bundle/product_bundle.json": bringupPB,
	}

	diffAddedDeps := func(base, got []string) []string {
		baseSet := make(map[string]bool, len(base))
		for _, dep := range base {
			baseSet[dep] = true
		}
		var added []string
		for _, dep := range got {
			if !baseSet[dep] {
				added = append(added, dep)
			}
		}
		return added
	}

	testCases := []struct {
		name         string
		testSpec     build.TestSpec
		wantAddedDep []string
		forbiddenDep []string
	}{
		{
			name:     "core",
			testSpec: coreSpec,
			wantAddedDep: []string{
				"product_bundles.json",
				"product_bundle/product_bundle.json",
				"product_bundle/system_a/fuchsia.zbi",
				"product_bundle/system_a/fuchsia.vbmeta",
				"product_bundle/system_a/fxfs.sparse.blk",
			},
			forbiddenDep: []string{
				"product_bundle/partitions/fuchsia.esp.blk",
				"product_bundle/system_a/fvm.fastboot.blk",
				"product_bundle/system_a/qemu-kernel.bin",
				"product_bundle/system_r/zedboot.zbi",
				"product_bundle/system_r/zedboot.vbmeta",
			},
		},
		{
			name:     "bringup",
			testSpec: bringupSpec,
			wantAddedDep: []string{
				"product_bundles.json",
				"boot-test_product_bundle/product_bundle.json",
				"boot-test_product_bundle/system_a/bringup.zbi",
			},
			forbiddenDep: []string{
				"boot-test_product_bundle/partitions/fuchsia.esp.blk",
				"boot-test_product_bundle/system_r/zedboot.zbi",
			},
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			legacyShards, _ := runTestsharder(t, testCase{
				testSpecs:     []build.TestSpec{tc.testSpec},
				params:        &proto.Params{UseStaticBootloader: false},
				checkoutFiles: checkoutFiles,
			})
			if len(legacyShards) != 1 {
				t.Fatalf("legacy got %d shards, want 1", len(legacyShards))
			}

			gotLegacySet := make(map[string]bool, len(legacyShards[0].Deps))
			for _, dep := range legacyShards[0].Deps {
				gotLegacySet[dep] = true
			}
			for _, dep := range append(append([]string{}, tc.wantAddedDep...), tc.forbiddenDep...) {
				if gotLegacySet[dep] {
					t.Errorf("legacy GCE shard unexpectedly included dep %q", dep)
				}
			}

			staticShards, _ := runTestsharder(t, testCase{
				testSpecs:     []build.TestSpec{tc.testSpec},
				params:        &proto.Params{UseStaticBootloader: true},
				checkoutFiles: checkoutFiles,
			})
			if len(staticShards) != 1 {
				t.Fatalf("static bootloader got %d shards, want 1", len(staticShards))
			}

			wantAdded := append([]string(nil), tc.wantAddedDep...)
			sort.Strings(wantAdded)
			gotAdded := diffAddedDeps(legacyShards[0].Deps, staticShards[0].Deps)
			sort.Strings(gotAdded)
			if diff := cmp.Diff(wantAdded, gotAdded); diff != "" {
				t.Errorf("static bootloader added deps mismatch (-want +got):\n%s", diff)
			}
			for _, forbidden := range tc.forbiddenDep {
				for _, dep := range staticShards[0].Deps {
					if dep == forbidden {
						t.Errorf("static bootloader GCE shard unexpectedly included dep %q", forbidden)
					}
				}
			}
		})
	}
}

func randomPartitioningTestCase(seed uint64, jitterPercent int) testCase {
	return testCase{
		flags: testsharderFlags{
			randomShardPartitioningSeed:          seed,
			randomShardPartitioningJitterPercent: jitterPercent,
		},
		params: &proto.Params{
			TargetDuration: &durationpb.Duration{Seconds: 60},
		},
		testSpecs: []build.TestSpec{
			fuchsiaTestSpec("test0"),
			fuchsiaTestSpec("test1"),
			fuchsiaTestSpec("test2"),
			fuchsiaTestSpec("test3"),
			fuchsiaTestSpec("test4"),
			fuchsiaTestSpec("test5"),
			fuchsiaTestSpec("test6"),
			fuchsiaTestSpec("test7"),
		},
		testDurations: []build.TestDuration{
			{Name: packageURL("test0"), MedianDuration: 30 * time.Second},
			{Name: packageURL("test1"), MedianDuration: 28 * time.Second},
			{Name: packageURL("test2"), MedianDuration: 26 * time.Second},
			{Name: packageURL("test3"), MedianDuration: 24 * time.Second},
			{Name: packageURL("test4"), MedianDuration: 22 * time.Second},
			{Name: packageURL("test5"), MedianDuration: 20 * time.Second},
			{Name: packageURL("test6"), MedianDuration: 18 * time.Second},
			{Name: packageURL("test7"), MedianDuration: 16 * time.Second},
		},
	}
}

func TestRandomShardPartitioning(t *testing.T) {
	runStatsTest := func(t *testing.T, tc testCase) ([]testsharder.Shard, map[string]any) {
		t.Helper()
		statsPath := filepath.Join(t.TempDir(), "stats.json")
		tc.flags.statsOutputFile = statsPath
		shards, _ := runTestsharder(t, tc)
		var stats map[string]any
		if err := jsonutil.ReadFromFile(statsPath, &stats); err != nil {
			t.Fatal(err)
		}
		return shards, stats
	}

	runWithSeed := func(t *testing.T, seed uint64, jitterPercent int) ([][]string, map[string]any) {
		t.Helper()
		shards, stats := runStatsTest(t, randomPartitioningTestCase(seed, jitterPercent))
		var shardTestNames [][]string
		for _, s := range shards {
			var names []string
			for _, test := range s.Tests {
				names = append(names, test.Name)
			}
			sort.Strings(names)
			shardTestNames = append(shardTestNames, names)
		}
		sort.Slice(shardTestNames, func(i, j int) bool {
			return shardTestNames[i][0] < shardTestNames[j][0]
		})
		return shardTestNames, stats
	}

	const seed1 = 12345
	const seed2 = 54321

	expectedUnrandomized := [][]string{
		{packageURL("test0"), packageURL("test7")},
		{packageURL("test1"), packageURL("test6")},
		{packageURL("test2"), packageURL("test5")},
		{packageURL("test3"), packageURL("test4")},
	}

	testCases := []struct {
		name          string
		seed          uint64
		jitterPercent int
		want          [][]string
		wantStats     map[string]any
	}{
		{
			name:          "seed 0 and jitter 0 is unrandomized",
			seed:          0,
			jitterPercent: 0,
			want:          expectedUnrandomized,
			wantStats:     map[string]any{"longest_shard_duration_secs": float64(46)},
		},
		{
			name:          "seed 0 ignores non-zero jitter",
			seed:          0,
			jitterPercent: 20,
			want:          expectedUnrandomized,
			wantStats:     map[string]any{"longest_shard_duration_secs": float64(46)},
		},
		{
			// Partitioning is unchanged (46s), but the unrandomized baseline
			// field is still included because seed != 0.
			name:          "jitter 0 ignores non-zero seed",
			seed:          seed2,
			jitterPercent: 0,
			want:          expectedUnrandomized,
			wantStats: map[string]any{
				"longest_shard_duration_secs":              float64(46),
				"longest_shard_duration_unrandomized_secs": float64(46),
				"random_shard_partitioning_jitter_percent": float64(0),
			},
		},
		{
			// Smaller jitter only partly perturbs the partitioning: two shards
			// stay unchanged while test4 and test5 swap shards.
			name:          "seed2 with 10% jitter partly perturbs partitioning",
			seed:          seed2,
			jitterPercent: 10,
			want: [][]string{
				{packageURL("test0"), packageURL("test7")},
				{packageURL("test1"), packageURL("test6")},
				{packageURL("test2"), packageURL("test4")},
				{packageURL("test3"), packageURL("test5")},
			},
			wantStats: map[string]any{
				"longest_shard_duration_secs":              float64(48),
				"longest_shard_duration_unrandomized_secs": float64(46),
				"random_shard_partitioning_jitter_percent": float64(10),
			},
		},
		{
			// Increasing jitter to 20% moves more tests across shards.
			name:          "seed2 with 20% jitter",
			seed:          seed2,
			jitterPercent: 20,
			want: [][]string{
				{packageURL("test0"), packageURL("test7")},
				{packageURL("test1"), packageURL("test4")},
				{packageURL("test2"), packageURL("test6")},
				{packageURL("test3"), packageURL("test5")},
			},
			wantStats: map[string]any{
				"longest_shard_duration_secs":              float64(50),
				"longest_shard_duration_unrandomized_secs": float64(46),
				"random_shard_partitioning_jitter_percent": float64(20),
			},
		},
		{
			// Larger jitter of 50% changes all four shards.
			name:          "seed2 with 50% jitter",
			seed:          seed2,
			jitterPercent: 50,
			want: [][]string{
				{packageURL("test0"), packageURL("test4")},
				{packageURL("test1"), packageURL("test2")},
				{packageURL("test3"), packageURL("test6")},
				{packageURL("test5"), packageURL("test7")},
			},
			wantStats: map[string]any{
				"longest_shard_duration_secs":              float64(54),
				"longest_shard_duration_unrandomized_secs": float64(46),
				"random_shard_partitioning_jitter_percent": float64(50),
			},
		},
		{
			name:          "seed1 with 20% jitter",
			seed:          seed1,
			jitterPercent: 20,
			want: [][]string{
				{packageURL("test0"), packageURL("test7")},
				{packageURL("test1"), packageURL("test2")},
				{packageURL("test3"), packageURL("test6")},
				{packageURL("test4"), packageURL("test5")},
			},
			wantStats: map[string]any{
				"longest_shard_duration_secs":              float64(54),
				"longest_shard_duration_unrandomized_secs": float64(46),
				"random_shard_partitioning_jitter_percent": float64(20),
			},
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			got, gotStats := runWithSeed(t, tc.seed, tc.jitterPercent)
			if diff := cmp.Diff(tc.want, got); diff != "" {
				t.Errorf("partitioning mismatch for seed=%d jitter=%d (-want +got):\n%s", tc.seed, tc.jitterPercent, diff)
			}
			if diff := cmp.Diff(tc.wantStats, gotStats); diff != "" {
				t.Errorf("stats mismatch for seed=%d jitter=%d (-want +got):\n%s", tc.seed, tc.jitterPercent, diff)
			}
		})
	}

	t.Run("flag validation", func(t *testing.T) {
		for _, jitterPercent := range []int{-1, 101} {
			tc := testCase{
				flags: testsharderFlags{
					randomShardPartitioningJitterPercent: jitterPercent,
				},
			}
			if _, err := executeTestCase(t, tc); err == nil {
				t.Errorf("expected error for jitterPercent=%d, got nil", jitterPercent)
			}
		}

		for _, jitterPercent := range []int{0, 100} {
			tc := testCase{
				flags: testsharderFlags{
					randomShardPartitioningSeed:          12345,
					randomShardPartitioningJitterPercent: jitterPercent,
				},
			}
			if _, err := executeTestCase(t, tc); err != nil {
				t.Errorf("unexpected error for jitterPercent=%d: %v", jitterPercent, err)
			}
		}
	})

	t.Run("stats output file", func(t *testing.T) {
		// Verify that use of omitempty for fields works as expected.
		t.Run("zero duration keeps baseline field when randomization enabled", func(t *testing.T) {
			tc := testCase{
				flags: testsharderFlags{
					randomShardPartitioningSeed:          12345,
					randomShardPartitioningJitterPercent: 20,
				},
			}
			_, got := runStatsTest(t, tc)
			want := map[string]any{
				"longest_shard_duration_secs":              float64(0),
				"longest_shard_duration_unrandomized_secs": float64(0),
				"random_shard_partitioning_jitter_percent": float64(20),
			}
			if diff := cmp.Diff(want, got); diff != "" {
				t.Errorf("stats mismatch (-want +got):\n%s", diff)
			}
		})

		t.Run("excludes skipped shards", func(t *testing.T) {
			tc := testCase{
				flags: testsharderFlags{
					skipUnaffected: true,
				},
				testSpecs: []build.TestSpec{
					fuchsiaTestSpec("affected_test"),
					fuchsiaTestSpec("skipped_test"),
				},
				testList: []build.TestListEntry{
					testListEntry("affected_test", true),
					testListEntry("skipped_test", true),
				},
				testDurations: []build.TestDuration{
					{Name: packageURL("affected_test"), MedianDuration: 10 * time.Second},
					{Name: packageURL("skipped_test"), MedianDuration: 2 * time.Minute},
				},
				affectedTests: []string{packageURL("affected_test")},
			}
			_, got := runStatsTest(t, tc)
			want := map[string]any{"longest_shard_duration_secs": float64(10)}
			if diff := cmp.Diff(want, got); diff != "" {
				t.Errorf("stats mismatch (-want +got):\n%s", diff)
			}
		})

		t.Run("includes multiplied shards", func(t *testing.T) {
			// Add a multiplied test whose shard takes 48s (between the 46s
			// unrandomized and 50s randomized non-multiplied shard maxes).
			tc := randomPartitioningTestCase(54321, 20)
			tc.testSpecs = append(tc.testSpecs, fuchsiaTestSpec("mult_test"))
			tc.testDurations = append(tc.testDurations, build.TestDuration{
				Name:           packageURL("mult_test"),
				MedianDuration: 12 * time.Second,
			})
			tc.modifiers = []testsharder.TestModifier{
				{Name: packageURL("mult_test"), TotalRuns: 4},
			}
			_, got := runStatsTest(t, tc)
			want := map[string]any{
				"longest_shard_duration_secs":              float64(50),
				"longest_shard_duration_unrandomized_secs": float64(48),
				"random_shard_partitioning_jitter_percent": float64(20),
			}
			if diff := cmp.Diff(want, got); diff != "" {
				t.Errorf("stats mismatch (-want +got):\n%s", diff)
			}
		})
	})
}

type fakeModules struct {
	testSpecs           []build.TestSpec
	testList            string
	testDurations       []build.TestDuration
	packageRepositories []build.PackageRepo
	productBundles      []build.ProductBundle
}

func (m *fakeModules) Platforms() []build.DimensionSet {
	return []build.DimensionSet{
		{
			"device_type": "AEMU",
		},
		{
			"device_type": "QEMU",
		},
		{
			"device_type": "NUC",
		},
		{
			"device_type": "GCE",
		},
		{
			"cpu": "x64",
			"os":  "Linux",
		},
		{
			"cpu":             "x64",
			"os":              "Linux",
			"other_dimension": "foo",
		},
		{
			"cpu":             "x64",
			"os":              "Linux",
			"other_dimension": "bar",
		},
	}
}

func (m *fakeModules) Args() build.Args {
	return build.Args{
		"build_info_product": json.RawMessage(`"core"`),
		"build_info_board":   json.RawMessage(`"x64"`),
		"target_cpu":         json.RawMessage(`"x64"`),
		"compilation_mode":   json.RawMessage(`"debug"`),
		"select_variant":     json.RawMessage(`["coverage"]`),
	}
}

func (m *fakeModules) ModulePaths() ([]string, error)           { return []string{}, nil }
func (m *fakeModules) TestListLocation() []string               { return []string{testListPath} }
func (m *fakeModules) TestSpecs() []build.TestSpec              { return m.testSpecs }
func (m *fakeModules) TestDurations() []build.TestDuration      { return m.testDurations }
func (m *fakeModules) PackageRepositories() []build.PackageRepo { return m.packageRepositories }
func (m *fakeModules) PrebuiltVersions() ([]build.PrebuiltVersion, error) {
	return []build.PrebuiltVersion{
		{
			Name:    "fuchsia/third_party/android/aemu/release-gfxstream/${platform}",
			Version: "aemu_version",
		},
		{
			Name:    "fuchsia/third_party/qemu/${platform}",
			Version: "qemu_version",
		},
		{
			Name:    "fuchsia/third_party/crosvm/${platform}",
			Version: "crosvm_version",
		},
		{
			Name:    "fuchsia/third_party/edk2",
			Version: "edk2_version",
		},
		{
			Name:    "fuchsia/firmware/arm-trusted-firmware-qemu-bios",
			Version: "arm-trusted-firmware-qemu-bios_version",
		},
	}, nil
}
func (m *fakeModules) ProductBundles() []build.ProductBundle { return m.productBundles }
func (m *fakeModules) TefmocheckRulesManifest() []string     { return []string{} }
func (m *fakeModules) Tools() build.Tools {
	var tools build.Tools
	for _, tool := range []string{
		"ffx", "botanist", "ssh", "llvm-profdata",
		"fvm", "zbi", "llvm-symbolizer", "symbolizer",
		"tefmocheck", "triage", "resultdb", "perfcompare",
		"test_filterer", "test-pilot",
	} {
		tools = append(tools, build.Tool{
			Name: tool,
			Path: fmt.Sprintf("host_x64/%s", tool),
			OS:   "linux",
			CPU:  "x64",
		})
	}
	return tools
}
func (m *fakeModules) TriageSources() []string { return []string{} }

func packageURL(basename string) string {
	return fmt.Sprintf("fuchsia-pkg://fuchsia.com/%s#meta/%s.cm", basename, basename)
}

func fuchsiaTestSpec(basename string, deviceTypes ...string) build.TestSpec {
	var envs []build.Environment
	if len(deviceTypes) == 0 {
		deviceTypes = []string{"AEMU"}
	}
	for _, d := range deviceTypes {
		envs = append(envs, build.Environment{
			Dimensions: build.DimensionSet{
				"device_type": d,
			},
		})
	}
	return build.TestSpec{
		Test: build.Test{
			Name:        packageURL(basename),
			PackageURL:  packageURL(basename),
			OS:          "fuchsia",
			CPU:         "x64",
			Label:       fmt.Sprintf("//src/something:%s(//build/toolchain/fuchsia:x64)", basename),
			SourceLabel: fmt.Sprintf("//src/something:%s", basename),
		},
		Envs:       envs,
		ExpectsSSH: true,
	}
}

func isolated(spec build.TestSpec) build.TestSpec {
	spec.Isolated = true
	return spec
}

func bootTestSpec(basename string) build.TestSpec {
	return build.TestSpec{
		Test: build.Test{
			Name:        packageURL(basename),
			PackageURL:  packageURL(basename),
			OS:          "fuchsia",
			CPU:         "x64",
			Label:       fmt.Sprintf("//src/something:%s(//build/toolchain/fuchsia:x64)", basename),
			SourceLabel: fmt.Sprintf("//tools/other:%s", basename),
		},
		Envs: []build.Environment{
			{
				Dimensions: build.DimensionSet{
					"device_type": "AEMU",
				},
			},
		},
		ProductBundle: "boot-test_product_bundle",
		IsBootTest:    true,
	}
}

func hostTestSpec(basename string) build.TestSpec {
	testPath := fmt.Sprintf("host_x64/%s", basename)
	return build.TestSpec{
		Test: build.Test{
			Name:            testPath,
			Path:            testPath,
			OS:              "linux",
			CPU:             "x64",
			Label:           fmt.Sprintf("//tools/other:%s(//build/toolchain/host_x64)", basename),
			SourceLabel:     fmt.Sprintf("//tools/other:%s", basename),
			RuntimeDepsFile: filepath.Join("runtime_deps", basename+".json"),
		},
		Envs: []build.Environment{
			{
				Dimensions: build.DimensionSet{
					"cpu": "x64",
					"os":  "Linux",
				},
			},
		},
	}
}

func testListEntry(basename string, hermetic bool) build.TestListEntry {
	return build.TestListEntry{
		Name: packageURL(basename),
		Tags: []build.TestTag{
			{Key: "hermetic", Value: strconv.FormatBool(hermetic)},
		},
	}
}

func writeDeps(t *testing.T, buildDir string, testSpecs []build.TestSpec) {
	t.Helper()
	// Write runtime deps files.
	for _, testSpec := range testSpecs {
		if testSpec.Path != "" {
			touchFile(t, filepath.Join(buildDir, testSpec.Path))
		}
		if testSpec.RuntimeDepsFile == "" {
			continue
		}
		absPath := filepath.Join(buildDir, testSpec.RuntimeDepsFile)
		if err := os.MkdirAll(filepath.Dir(absPath), 0o700); err != nil {
			t.Fatal(err)
		}
		runtimeDeps := []string{"host_x64/dep1", "host_x64/dep2"}
		if err := jsonutil.WriteToFile(absPath, runtimeDeps); err != nil {
			t.Fatal(err)
		}
		for _, dep := range runtimeDeps {
			touchFile(t, filepath.Join(buildDir, dep))
		}
	}
}

func touchFile(t *testing.T, path string) {
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, nil, 0o600); err != nil {
		t.Fatal(err)
	}
}

// readShards deserializes testsharder output from a JSON file.
func readShards(t *testing.T, path string) []testsharder.Shard {
	var shards []testsharder.Shard
	if err := jsonutil.ReadFromFile(path, &shards); err != nil {
		if errors.Is(err, os.ErrNotExist) && strings.HasPrefix(path, *goldensDir) {
			t.Fatalf("Golden file for case %q does not exist. To create it, run tools/integration/testsharder/update_goldens.sh", t.Name())
		}
		t.Fatal(err)
	}
	return shards
}

func writeTempJSONFile(t *testing.T, obj any) string {
	path := filepath.Join(t.TempDir(), "temp.json")
	if err := jsonutil.WriteToFile(path, obj); err != nil {
		t.Fatal(err)
	}
	return path
}

func writeTempFile(t *testing.T, contents string) string {
	path := filepath.Join(t.TempDir(), "temp.txt")
	if err := os.WriteFile(path, []byte(contents), 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}
