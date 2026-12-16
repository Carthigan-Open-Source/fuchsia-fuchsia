// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"encoding/json"
	"encoding/json/jsontext"
	jsonv2 "encoding/json/v2"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"golang.org/x/exp/slices"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/integration/testsharder"
	"go.fuchsia.dev/fuchsia/tools/integration/testsharder/proto"
	"go.fuchsia.dev/fuchsia/tools/lib/color"
	"go.fuchsia.dev/fuchsia/tools/lib/flagmisc"
	"go.fuchsia.dev/fuchsia/tools/lib/hostplatform"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"

	"go.fuchsia.dev/fuchsia/tools/integration/testsharder/metadata"
	"google.golang.org/protobuf/encoding/prototext"
)

func usage() {
	fmt.Fprintf(flag.CommandLine.Output(), `testsharder [flags]

Shards tests produced by a build.

Flags:
`)
	flag.PrintDefaults()
}

type testsharderFlags struct {
	buildDir                             string
	checkoutDir                          string
	outputFile                           string
	statsOutputFile                      string
	modifiersPath                        string
	affectedTestsPath                    string
	affectedTestsMaxAttempts             int
	affectedOnly                         bool
	skipUnaffected                       bool
	preserveTestOrder                    bool
	productBundleOverride                string
	testsharderParamsFile                string
	depsFile                             string
	ignoreMultiplyIsolatedLimit          bool
	allowedDeviceTypes                   flagmisc.StringsValue
	allowedHostDeviceTypes               flagmisc.StringsValue
	botDimensionsOverride                flagmisc.StringMapValue
	randomOrderInShardsSeed              uint64
	randomShardPartitioningSeed          uint64
	randomShardPartitioningJitterPercent int
}

func parseFlags() testsharderFlags {
	var flags testsharderFlags
	flag.StringVar(&flags.buildDir, "build-dir", "", "path to the fuchsia build directory root (required)")
	flag.StringVar(&flags.checkoutDir, "checkout-dir", "", "path to the fuchsia checkout directory root")
	flag.StringVar(&flags.outputFile, "output-file", "", "path to a file which will contain the shards as JSON, default is stdout")
	flag.StringVar(&flags.statsOutputFile, "stats-output-file", "", "path to an output file to which to write some statistics about sharding in JSON format")
	flag.StringVar(&flags.modifiersPath, "modifiers", "", "path to the json manifest containing tests to modify")
	flag.StringVar(&flags.affectedTestsPath, "affected-tests", "", "path to a file containing names of tests affected by the change being tested. One test name per line.")
	flag.IntVar(&flags.affectedTestsMaxAttempts, "affected-tests-max-attempts", 2, "maximum attempts for each affected test. Only applied to tests that are not multiplied")
	flag.BoolVar(&flags.affectedOnly, "affected-only", false, "whether to create test shards for only the affected tests found in either the modifiers file or the affected-tests file.")
	flag.BoolVar(&flags.skipUnaffected, "skip-unaffected", false, "whether the shards should ignore hermetic, unaffected tests")
	flag.BoolVar(&flags.preserveTestOrder, "preserve-order", false, "whether to preserve the test order of affected tests provided through the modifiers file. This only has an effect if used with --affected-only and --skip-unaffected and will run all affected tests in one shard.")
	flag.StringVar(&flags.productBundleOverride, "product-bundle", "", "default product bundle to override the one in the testsharder params.")
	flag.StringVar(&flags.testsharderParamsFile, "params-file", "", "path to the testsharder params file")
	flag.StringVar(&flags.depsFile, "deps-file", "", "path to a file to write all the builder deps to in the format expected from `cas archive -paths-json`.")
	flag.BoolVar(&flags.ignoreMultiplyIsolatedLimit, "ignore-multiply-limit", false, "whether to ignore the limit on multiplied runs per isolated test")
	flag.Var(&flags.allowedDeviceTypes, "allowed-device-type", "the device types to run tests on. If disabled_device_types is set in the testsharder params, that will take precedence.")
	flag.Var(&flags.allowedHostDeviceTypes, "allowed-host-device-type", "the host device types to run tests on.")
	flag.Var(&flags.botDimensionsOverride, "bot-dimension", "swarming dimension of the bot to run tests on: id, pool, etc. Set a key-value pair (e.g., -bot-dimension key=value). Can be repeated.")
	flag.Uint64Var(&flags.randomOrderInShardsSeed, "random-order-in-shards-seed", 0, "seed for randomizing test order within shards (0 means no randomization)")
	flag.Uint64Var(&flags.randomShardPartitioningSeed, "random-shard-partitioning-seed", 0, "seed for randomizing the division of tests into shards (0 means no randomization)")
	flag.IntVar(&flags.randomShardPartitioningJitterPercent, "random-shard-partitioning-jitter-percent", 15, "percentage of jitter to apply to test durations when randomizing shard partitioning (0 to 100)")

	flag.Usage = usage

	flag.Parse()

	return flags
}

// ReadParams deserializes a Params proto from a textproto file.
func ReadParams(path string) (*proto.Params, error) {
	bytes, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var message proto.Params
	if err := prototext.Unmarshal(bytes, &message); err != nil {
		return nil, err
	}
	if message.MaxShardsPerEnv == 0 {
		message.MaxShardsPerEnv = 8
	}
	return &message, nil
}

func main() {
	l := logger.NewLogger(logger.ErrorLevel, color.NewColor(color.ColorAuto), os.Stdout, os.Stderr, "")
	// testsharder is expected to complete quite quickly, so it's generally not
	// useful to include timestamps in logs. File names can be helpful though.
	l.SetFlags(logger.Lshortfile)
	ctx := logger.WithLogger(context.Background(), l)
	ctx, cancel := signal.NotifyContext(ctx, syscall.SIGTERM, syscall.SIGINT)
	defer cancel()

	if err := mainImpl(ctx); err != nil {
		logger.Fatalf(ctx, "%s", err.Error())
	}
}

func mainImpl(ctx context.Context) error {
	flags := parseFlags()
	if flags.testsharderParamsFile == "" {
		return fmt.Errorf("must provide a -params-file")

	}
	params, err := ReadParams(flags.testsharderParamsFile)
	if err != nil {
		return err
	}

	if flags.buildDir == "" {
		return fmt.Errorf("must specify a Fuchsia build output directory")
	}

	m, err := build.NewModules(flags.buildDir)
	if err != nil {
		return err
	}
	return execute(ctx, flags, params, m)
}

type buildModules interface {
	Args() build.Args
	ModulePaths() ([]string, error)
	Platforms() []build.DimensionSet
	TefmocheckRulesManifest() []string
	TestSpecs() []build.TestSpec
	TestListLocation() []string
	TestDurations() []build.TestDuration
	Tools() build.Tools
	TriageSources() []string
	PackageRepositories() []build.PackageRepo
	PrebuiltVersions() ([]build.PrebuiltVersion, error)
	ProductBundles() []build.ProductBundle
}

// for testability
var getHostPlatform = func() (string, error) {
	return hostplatform.Name()
}

// This is a portion of the sharding logic that we run twice, with
// randomization of partitioning enabled and disabled, to provide some stats
// for comparing between those two cases.
//
// This covers partitioning of tests into shards based on target durations and
// puts multiplied tests in separate shards.
//
// Note: This may modify the shard slices passed to it (and their Tests slices)
// via WithTargetDuration and SplitOutMultipliers. Callers that need to reuse
// the inputs should clone them first.
func partitionAndMultiplyShards(
	ctx context.Context,
	shards []*testsharder.Shard,
	multipliedShards []*testsharder.Shard,
	multipliedAffectedShards []*testsharder.Shard,
	targetDuration time.Duration,
	params *proto.Params,
	flags testsharderFlags,
	testDurations testsharder.TestDurationsMap,
	partitionSeed uint64,
) ([]*testsharder.Shard, time.Duration) {
	maxShardsPerEnv := int(params.MaxShardsPerEnv)
	if flags.preserveTestOrder {
		// With preserveTestOrder, all tests for a given environment
		// should run in the same shard.
		maxShardsPerEnv = 1
	}
	partitionedShards, newTargetDuration := testsharder.WithTargetDuration(
		shards,
		targetDuration,
		int(params.TargetTestCount),
		int(params.MaxShardSize),
		maxShardsPerEnv,
		testDurations,
		partitionSeed,
		flags.randomShardPartitioningJitterPercent,
	)

	// Add the multiplied shards back into the list of shards to run.
	if newTargetDuration > targetDuration {
		targetDuration = newTargetDuration
	}
	targetTestCount := int(params.TargetTestCount)
	if flags.preserveTestOrder {
		// Set the target duration and target test count to 0 to force
		// SplitOutMultipliers() to keep all multiplied tests in one
		// shard.
		targetDuration = 0
		targetTestCount = 0
	}
	multipliedShards = testsharder.SplitOutMultipliers(
		ctx,
		multipliedShards,
		testDurations,
		targetDuration,
		targetTestCount,
		testsharder.MaxMultipliedRunsPerShard,
		testsharder.MultipliedShardPrefix,
		flags.ignoreMultiplyIsolatedLimit,
	)
	multipliedAffectedShards = testsharder.SplitOutMultipliers(
		ctx,
		multipliedAffectedShards,
		testDurations,
		targetDuration,
		targetTestCount,
		testsharder.MaxMultipliedRunsPerShard,
		testsharder.AffectedShardPrefix,
		flags.ignoreMultiplyIsolatedLimit,
	)
	allShards := append(multipliedAffectedShards, partitionedShards...)
	allShards = append(allShards, multipliedShards...)
	return allShards, testsharder.LongestShardDuration(allShards, testDurations)
}

func execute(ctx context.Context, flags testsharderFlags, params *proto.Params, m buildModules) error {
	if flags.depsFile != "" && flags.outputFile == "" {
		return fmt.Errorf("output-file needs to be set if deps-file is set")
	}

	if flags.productBundleOverride != "" {
		params.ProductBundleName = flags.productBundleOverride
	}

	targetDuration := params.TargetDuration.AsDuration()
	if params.TargetTestCount > 0 && targetDuration > 0 {
		return fmt.Errorf("max-shard-size and target-duration-secs cannot both be set")
	}

	if params.MaxShardSize > 0 {
		if params.TargetTestCount > 0 {
			return fmt.Errorf("max-shard-size has no effect when used with target-test-count")
		}
		if targetDuration == 0 {
			// If no target duration is set, then max shard size will effectively just
			// become the target test count.
			params.TargetTestCount = params.MaxShardSize
		}
	}

	if flags.preserveTestOrder && (!flags.affectedOnly || !flags.skipUnaffected) {
		return fmt.Errorf("--preserve-order only has effect if used with both --affected-only and --skip-unaffected.")
	} else if flags.preserveTestOrder && (flags.affectedTestsPath != "" || flags.modifiersPath == "") {
		return fmt.Errorf("--preserve-order only has effect when used with the --modifiers file")
	}

	if flags.randomShardPartitioningJitterPercent < 0 || flags.randomShardPartitioningJitterPercent > 100 {
		return fmt.Errorf("-random-shard-partitioning-jitter-percent must be between 0 and 100, got %d", flags.randomShardPartitioningJitterPercent)
	}

	perTestTimeout := params.PerTestTimeout.AsDuration()

	if err := testsharder.ValidateTests(m.TestSpecs(), m.Platforms()); err != nil {
		return err
	}

	opts := &testsharder.ShardOptions{
		Tags:   params.EnvironmentTags,
		UseTCG: params.UseTcg,
		// Perf tests aren't put into separate shards with --preserve-order,
		// which assumes one shard per environment (maxShardsPerEnv=1) and
		// runs tests in a fixed order.
		SeparatePerfShards: !flags.preserveTestOrder,
	}
	// Pass in the test-list to carry over tags to the shards.
	testListPath := filepath.Join(flags.buildDir, m.TestListLocation()[0])
	testListEntries, err := build.LoadTestList(testListPath)
	if err != nil {
		return err
	}

	// The "cpu" dimension for host and emulator tests has an effective default
	// value set by the recipes corresponding to the value of the "target_cpu"
	// GN arg. If test X sets "cpu" to its default value and test Y doesn't set
	// "cpu", the two tests should still be sharded together.
	//
	// TODO(olivernewman): It's hacky to hardcode the defaults here when they're
	// actually applied by recipes. Centralize the default values in the build
	// system.
	testSpecs := m.TestSpecs()
	metadataMap, err := metadata.GetMetadata(testSpecs, flags.checkoutDir)
	if err != nil {
		return err
	}
	var defaultCPU string
	if err := m.Args().Get("target_cpu", &defaultCPU); err != nil {
		return fmt.Errorf("failed to look up value of target_cpu arg: %w", err)
	}
	opts.DefaultCPU = defaultCPU
	shards, err := testsharder.MakeShards(testSpecs, testListEntries, opts, metadataMap)
	if err != nil {
		return fmt.Errorf("failed to make shards: %w", err)
	}

	var shardsToRun []*testsharder.Shard
	for _, s := range shards {
		dt := s.Env.Dimensions.DeviceType()
		if dt != "" && slices.Contains(params.DisabledDeviceTypes, dt) {
			logger.Debugf(ctx, "skipping shard %s with disabled device type: %s", s.Name, dt)
			continue
		}
		if dt != "" && len(flags.allowedDeviceTypes) > 0 && !slices.Contains(flags.allowedDeviceTypes, dt) {
			continue
		}
		hdt := s.Env.Dimensions.HostDeviceType()
		if hdt != "" && len(flags.allowedHostDeviceTypes) > 0 && !slices.Contains(flags.allowedHostDeviceTypes, hdt) {
			continue
		}
		shardsToRun = append(shardsToRun, s)
	}
	shards = shardsToRun

	if perTestTimeout > 0 {
		testsharder.ApplyTestTimeouts(shards, perTestTimeout)
	}

	testDurations := testsharder.NewTestDurationsMap(m.TestDurations())
	shards = testsharder.AddExpectedDurationTags(shards, testDurations)

	hasAffectedModifiers := false
	var modifiers []testsharder.ModifierMatch
	if flags.modifiersPath != "" {
		modifiers, err = testsharder.LoadTestModifiers(ctx, m.TestSpecs(), flags.modifiersPath)
		if err != nil {
			return err
		}
		for _, mod := range modifiers {
			if mod.Modifier.Affected {
				hasAffectedModifiers = true
				break
			}
		}
		// Apply user-defined modifiers.
		shards, err = testsharder.ApplyModifiers(shards, modifiers)
		if err != nil {
			return err
		}
	}

	// Remove the multiplied shards from the set of shards to analyze for
	// affected tests, as we want to run these shards regardless of whether
	// the associated tests are affected.
	multiplied := func(t testsharder.Test) bool {
		return t.RunAlgorithm == testsharder.StopOnFailure
	}
	multipliedShards, nonMultipliedShards := testsharder.PartitionShards(shards, multiplied, "")

	if flags.affectedTestsPath != "" {
		affectedTestBytes, err := os.ReadFile(flags.affectedTestsPath)
		if err != nil {
			return fmt.Errorf("failed to read affectedTestsPath (%s): %w", flags.affectedTestsPath, err)
		}
		affectedTestNames := strings.Split(strings.TrimSpace(string(affectedTestBytes)), "\n")
		if len(affectedTestNames) == 1 && affectedTestNames[0] == "" {
			// If the affected tests file is empty, strings.Split()
			// will return a list of one element with the empty string
			// in it.
			// If there are no affected tests, that means we weren't
			// able to determine which tests were affected so we should
			// run all tests.
			flags.skipUnaffected = false
		}
		affectedModifiers, err := testsharder.AffectedModifiers(m.TestSpecs(), affectedTestNames, flags.affectedTestsMaxAttempts, int(params.AffectedTestsMultiplyThreshold))
		if err != nil {
			return err
		}
		// Apply affected modifiers to both multiplied and non-multiplied shards
		// so that tests in all shards are correctly labeled as affected.
		multipliedShards, err = testsharder.ApplyModifiers(multipliedShards, affectedModifiers)
		if err != nil {
			return err
		}
		nonMultipliedShards, err = testsharder.ApplyModifiers(nonMultipliedShards, affectedModifiers)
		if err != nil {
			return err
		}
	} else if !hasAffectedModifiers {
		// If no affected-tests file was provided, we don't know which tests
		// were affected, so run all tests.
		flags.skipUnaffected = false
	}

	// Remove the multiplied affected shards from the set of shards to analyze for
	// affected tests, as we want to run these shards separately from the rest.
	multipliedAffected := func(t testsharder.Test) bool {
		return t.Affected && t.RunAlgorithm == testsharder.StopOnFailure
	}
	multipliedAffectedShards, nonMultipliedShards := testsharder.PartitionShards(nonMultipliedShards, multipliedAffected, "")

	var skippedShards []*testsharder.Shard
	if flags.affectedOnly && flags.skipUnaffected {
		affected := func(t testsharder.Test) bool {
			return t.Affected
		}
		// Since we're only running affected shards, we don't need to add a prefix to the shard name.
		affectedShards, _ := testsharder.PartitionShards(nonMultipliedShards, affected, "")
		shards = affectedShards
	} else {
		// Filter out the affected, hermetic shards from the non-multiplied shards.
		hermeticAndAffected := func(t testsharder.Test) bool {
			return t.Affected && t.Hermetic()
		}
		affectedHermeticShards, unaffectedOrNonhermeticShards := testsharder.PartitionShards(nonMultipliedShards, hermeticAndAffected, testsharder.AffectedShardPrefix)
		shards = affectedHermeticShards

		// Filter out unaffected hermetic shards from the remaining shards.
		hermetic := func(t testsharder.Test) bool {
			return t.Hermetic()
		}
		unaffectedHermeticShards, nonhermeticShards := testsharder.PartitionShards(unaffectedOrNonhermeticShards, hermetic, testsharder.HermeticShardPrefix)
		if flags.skipUnaffected {
			// Mark the unaffected, hermetic shards skipped, as we don't need to
			// run them.
			skippedShards, err = testsharder.MarkShardsSkipped(unaffectedHermeticShards)
			if err != nil {
				return err
			}
		} else {
			shards = append(shards, unaffectedHermeticShards...)
		}
		// The shards should include:
		// 1. Affected hermetic shards
		// 2. Unaffected hermetic shards (may be skipped)
		// 3. Nonhermetic shards
		shards = append(shards, nonhermeticShards...)
	}

	stats := &testsharder.ShardStats{}
	// If randomization of partitioning is enabled, calculate what the
	// longest shard duration would be with that randomization *disabled*
	// so that we can report it for comparison.
	if flags.randomShardPartitioningSeed != 0 {
		// Clone inputs before calling because
		// partitionAndMultiplyShards may modify the shard slices and
		// their Tests slices in place.
		_, longestShardDurationUnrandomized := partitionAndMultiplyShards(
			ctx,
			testsharder.CloneShards(shards),
			testsharder.CloneShards(multipliedShards),
			testsharder.CloneShards(multipliedAffectedShards),
			targetDuration,
			params,
			flags,
			testDurations,
			0,
		)
		longestShardDurationUnrandomizedSecs := longestShardDurationUnrandomized.Seconds()
		stats.LongestShardDurationUnrandomizedSecs = &longestShardDurationUnrandomizedSecs
		stats.RandomShardPartitioningJitterPercent = &flags.randomShardPartitioningJitterPercent
	}

	shards, longestShardDuration := partitionAndMultiplyShards(
		ctx,
		shards,
		multipliedShards,
		multipliedAffectedShards,
		targetDuration,
		params,
		flags,
		testDurations,
		flags.randomShardPartitioningSeed,
	)
	stats.LongestShardDurationSecs = longestShardDuration.Seconds()

	if flags.randomOrderInShardsSeed != 0 {
		testsharder.RandomizeTestOrder(shards, uint32(flags.randomOrderInShardsSeed))
	}
	if flags.preserveTestOrder {
		// At this point, shards should only consist of tests defined in the modifiers
		// so we can reorder the tests according to the order of the modifiers.
		shards = testsharder.PreserveOrder(shards, modifiers)
	}

	platform, err := getHostPlatform()
	if err != nil {
		return err
	}
	ffxTool, err := m.Tools().LookupTool(platform, "ffx")
	if err != nil {
		return err
	}
	ffxPath := filepath.Join(flags.buildDir, ffxTool.Path)
	prebuiltVersions, err := m.PrebuiltVersions()
	if err != nil {
		return err
	}
	for _, s := range shards {
		// Pave = false means netboot = true. We set this after creating the shards
		// so that `netboot` doesn't get added to the shard names since this would
		// apply to all shards.
		if !params.Pave {
			s.Env.Netboot = true
		}
		if s.Env.Dimensions.DeviceType() == "" {
			continue
		}
		if err := testsharder.AddEmuVersion(s, prebuiltVersions); err != nil {
			return err
		}
		if err := testsharder.AddFFXDeps(s, flags.buildDir, m.Tools()); err != nil {
			return err
		}
		if s.ProductBundle == "" {
			s.ProductBundle = params.ProductBundleName
		}
		if s.ProductBundle == "" {
			return fmt.Errorf("-product-bundle-name must be provided")
		}
		pbPath := build.GetPbPathByName(m.ProductBundles(), s.ProductBundle)
		if pbPath == "" {
			return fmt.Errorf("product bundle %s is not included in the product_bundles.json manifest", s.ProductBundle)
		}
		if err := testsharder.AddImageDeps(ctx, s, flags.buildDir, pbPath, ffxPath, params.UseStaticBootloader); err != nil {
			return err
		}
	}

	if params.PerShardPackageRepos || params.HermeticDeps {
		pkgRepos := m.PackageRepositories()
		if len(pkgRepos) < 1 {
			return errors.New("build did not generate a package repository")
		}
		absPkgRepoPath := filepath.Join(flags.buildDir, pkgRepos[0].Path)
		if _, err := os.Stat(absPkgRepoPath); errors.Is(err, os.ErrNotExist) {
			logger.Warningf(ctx, "package repository %s does not exist, not creating per-shard package repos", absPkgRepoPath)
		} else if err != nil {
			return err
		} else {
			for _, s := range shards {
				if !s.ExpectsSSH {
					// A package repo is only needed for tests run over SSH and
					// thus unnecessary for shards running against product bundles
					// that don't support SSH.
					continue
				}
				if err := s.CreatePackageRepo(flags.buildDir, pkgRepos[0].Path, params.CacheTestPackages || params.HermeticDeps); err != nil {
					return err
				}
			}
		}
	}

	var variants []string
	if err := m.Args().Get("select_variant", &variants); err != nil {
		// variants may not be set, which is ok.
		logger.Debugf(ctx, "%s", err)
	}

	experiments, err := testsharder.GetEnabledExperiments(params.Experiments)
	if err != nil {
		return err
	}
	// If the shard timeout is provided in the params file, use that instead
	// of the computed shard timeout before constructing the base command.
	if params.ShardTimeout.AsDuration() > 0 {
		for _, s := range shards {
			s.TimeoutSecs = int(params.ShardTimeout.GetSeconds())
		}
	}
	for _, s := range shards {
		s.ExperimentSpecs = params.Experiments
		s.EnabledExperiments = experiments
		if err := testsharder.ConstructBaseCommand(s, flags.checkoutDir, flags.buildDir, m.Tools(), params, variants, experiments); err != nil {
			return err
		}
		if err := testsharder.ConstructTestsJSON(s, flags.buildDir); err != nil {
			return err
		}
		testsharder.GetBotDimensions(s, params, flags.botDimensionsOverride)
		if err := testsharder.GetBotanistConfig(s, flags.buildDir, m.Tools()); err != nil {
			return err
		}
	}

	if flags.depsFile != "" {
		if err := testsharder.AddShardDeps(ctx, shards, m.Args(), m.Tools()); err != nil {
			return err
		}
	}

	if err := testsharder.ExtractDeps(shards, flags.buildDir); err != nil {
		return err
	}

	// Add back the skipped shards so that we can process and upload results
	// downstream.
	shards = append(shards, skippedShards...)
	shards = testsharder.AddSummariesToShards(shards)

	f := os.Stdout
	if flags.outputFile != "" {
		var err error
		f, err = os.Create(flags.outputFile)
		if err != nil {
			return fmt.Errorf("unable to create %s: %v", flags.outputFile, err)
		}
		defer f.Close()
	}

	slices.SortFunc(shards, func(a, b *testsharder.Shard) int {
		return strings.Compare(a.Name, b.Name)
	})

	// Use 4-space indents so golden files are compatible with `fx format-code`.
	encoder := jsontext.NewEncoder(f, jsontext.WithIndent("    "))
	if err := jsonv2.MarshalEncode(
		encoder,
		&shards,
		jsonv2.Deterministic(true),
		json.FormatDurationAsNano(true),
		json.OmitEmptyWithLegacySemantics(true),
	); err != nil {
		return fmt.Errorf("failed to encode shards: %v", err)
	}

	if flags.depsFile != "" {
		var extraDeps []string
		buildAPIFiles, err := m.ModulePaths()
		if err != nil {
			return err
		}
		buildAPIFiles = append(buildAPIFiles, m.TriageSources()...)
		buildAPIFiles = append(buildAPIFiles, m.TefmocheckRulesManifest()...)
		for _, file := range buildAPIFiles {
			absPath := file
			if !filepath.IsAbs(absPath) {
				absPath = filepath.Join(flags.buildDir, file)
			}
			extraDeps = append(extraDeps, absPath)
		}
		absOutputFile, err := filepath.Abs(flags.outputFile)
		if err != nil {
			return fmt.Errorf("failed to get absolute path for %s: %w", flags.outputFile, err)
		}
		allDeps, err := testsharder.GetBuilderDeps(shards, flags.buildDir, flags.checkoutDir, m.Tools(), platform, append(extraDeps, absOutputFile))
		if err != nil {
			return err
		}
		if err := testsharder.WriteCASPathsJSONFile(allDeps, flags.buildDir, flags.checkoutDir, flags.depsFile); err != nil {
			return err
		}
	}

	if flags.statsOutputFile != "" {
		raw, err := json.MarshalIndent(stats, "", "    ")
		if err != nil {
			return fmt.Errorf("failed to encode stats: %v", err)
		}
		if err := os.WriteFile(flags.statsOutputFile, append(raw, '\n'), 0o600); err != nil {
			return fmt.Errorf("unable to create %s: %v", flags.statsOutputFile, err)
		}
	}

	// All shard names must be unique. Validate this *after* emitting the shards
	// so that it's easy to look at the output to see why dupes may have
	// occurred.
	if dupes := duplicatedShardNames(shards); len(dupes) > 0 {
		return fmt.Errorf("some shard names are repeated: %s", strings.Join(dupes, ", "))
	}
	return nil
}

func duplicatedShardNames(shards []*testsharder.Shard) []string {
	nameCounts := make(map[string][]build.Environment)
	for _, s := range shards {
		nameCounts[s.Name] = append(nameCounts[s.Name], s.Env)
	}
	var dupes []string
	for name, count := range nameCounts {
		if len(count) > 1 {
			dupes = append(dupes, fmt.Sprintf("%s:%v", name, count))
		}
	}
	return dupes
}
