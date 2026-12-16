// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package tefmocheck

import (
	"bytes"
	"cmp"
	"context"
	"fmt"
	"os/exec"
	"slices"
	"strings"
	"time"

	analysispb "go.chromium.org/luci/analysis/proto/v1"
	"go.chromium.org/luci/resultdb/pbutil"
	"google.golang.org/protobuf/encoding/protojson"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/lib/jsonutil"
	"go.fuchsia.dev/fuchsia/tools/testing/resultdb"
	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
)

const (
	// maxStabilityRequestBytes guards against piping pathologically large
	// requests into `rdb rpc`.
	maxStabilityRequestBytes = 1 << 20 // 1 MiB

	// maxStabilityBatchSize is the maximum number of test variants allowed per
	// LUCI Analysis QueryStability RPC request.
	maxStabilityBatchSize = 100

	defaultRPCTimeout = 15 * time.Second

	exonerationDryRunTagKey      = "luci_exoneration_v2_dry_run"
	exonerationFailureRateTagKey = "luci_exoneration_v2_failure_rate"
	exonerationFlakeRateTagKey   = "luci_exoneration_v2_flake_rate"
	exonerationCIEvidenceTagKey  = "luci_exoneration_v2_ci_evidence"
	exonerationIDSourceTagKey    = "luci_exoneration_v2_id_source"

	// minFreshFailureVerdicts is the minimum number of newer source verdicts
	// required before overriding an older ID's stability decision, preventing
	// 1-CL dry runs or initial post-migration runs from dropping active exonerations.
	minFreshFailureVerdicts = 5

	// defaultFlakeMinWindow mirrors luci-analysis.cfg flake_rate.min_window when
	// QueryStability responses omit criteria.
	defaultFlakeMinWindow = 100

	suiteExonerationExplanation = "Exonerated by LUCI Analysis stability check (all failing test cases were exonerated)."
)

// ExonerationConfig configures LUCI Analysis QueryStability evaluation.
type ExonerationConfig struct {
	DryRun             bool                       `json:"dry_run,omitempty"`
	MaxExoneratedTests int                        `json:"max_exonerated_tests,omitempty"`
	Project            string                     `json:"project"`
	LUCIAnalysisHost   string                     `json:"luci_analysis_host"`
	Variant            map[string]string          `json:"variant,omitempty"`
	GitilesCommit      *analysispb.GitilesCommit  `json:"gitiles_commit,omitempty"`
	Changelists        []*analysispb.GerritChange `json:"changelists,omitempty"`

	// RunRdbRPC allows unit tests to stub out the `rdb rpc` subprocess.
	RunRdbRPC func(ctx context.Context, host string, reqBytes []byte) ([]byte, error) `json:"-"`
}

// LoadExonerationConfig reads an ExonerationConfig JSON file.
func LoadExonerationConfig(path string) (*ExonerationConfig, error) {
	var cfg ExonerationConfig
	if err := jsonutil.ReadFromFile(path, &cfg); err != nil {
		return nil, fmt.Errorf("reading exoneration config: %w", err)
	}
	if cfg.Project == "" {
		return nil, fmt.Errorf("project is required")
	}
	if cfg.LUCIAnalysisHost == "" {
		return nil, fmt.Errorf("luci_analysis_host is required")
	}
	if cfg.MaxExoneratedTests < 0 {
		return nil, fmt.Errorf("max_exonerated_tests must be non-negative, got %d", cfg.MaxExoneratedTests)
	}
	return &cfg, nil
}

// ApplyStabilityExoneration queries LUCI Analysis QueryStability for failing
// tests in outputs.TestSummary and updates it in place (attaching dry-run tags
// when cfg.DryRun is true, or marking unstable failures EXONERATED when false).
func ApplyStabilityExoneration(ctx context.Context, cfg *ExonerationConfig, outputs *TestingOutputs) error {
	if cfg == nil || outputs == nil || outputs.TestSummary == nil || len(outputs.TestSummary.Tests) == 0 {
		return nil
	}
	if isMultipliedShard(outputs.SwarmingSummary) {
		return nil
	}

	summary := outputs.TestSummary

	failedTargets, testIDs := collectFailedTargetsAndTestIDs(summary.Tests)
	if len(testIDs) == 0 {
		return nil
	}
	if !cfg.DryRun && cfg.MaxExoneratedTests > 0 && len(failedTargets) > cfg.MaxExoneratedTests {
		return nil
	}

	stability, err := queryStability(ctx, cfg, testIDs)
	if err != nil {
		return err
	}

	applyStabilityVerdicts(cfg.DryRun, summary.Tests, failedTargets, stability)
	return nil
}

// isExonerableStatus excludes INFRA_FAIL (bot/harness failures surfaced as
// purple builds) and already-exonerated results.
func isExonerableStatus(status runtests.TestStatus) bool {
	return runtests.IsFailure(status) && status != runtests.TestExonerated && status != runtests.TestInfraFailure
}

func isMultipliedShard(s *SwarmingTaskSummary) bool {
	return s != nil && s.Results != nil && strings.HasPrefix(s.Results.Name, runtests.MultipliedShardPrefix)
}

func hasTestTag(tags []build.TestTag, key, value string) bool {
	for _, tag := range tags {
		if tag.Key == key && tag.Value == value {
			return true
		}
	}
	return false
}

// shouldExcludeTarget reports entries that disqualify all runs of t.Name from
// exoneration (synthetic tefmocheck entries, recovered retries/multiplied
// passes, infra failures, multiplied runs, and suite setup/teardown crashes).
func shouldExcludeTarget(t *runtests.TestDetails) bool {
	return t.IsTestingFailureMode ||
		t.Status == runtests.TestSuccess ||
		t.Status == runtests.TestInfraFailure ||
		hasTestTag(t.Tags, runtests.MultipliedRunTagKey, "true") ||
		(t.SetupSucceeded != nil && !*t.SetupSucceeded) ||
		(t.TeardownSucceeded != nil && !*t.TeardownSucceeded)
}

func caseIsInScope(tc *runtests.TestCaseResult) bool {
	return tc.SuiteName != "tefmocheck" && isExonerableStatus(tc.Status)
}

func encodeStructuredTestID(moduleName, scheme, coarseName, fineName, caseName string) string {
	return pbutil.EncodeTestID(pbutil.BaseTestIdentifier{
		ModuleName:   moduleName,
		ModuleScheme: scheme,
		CoarseName:   coarseName,
		FineName:     fineName,
		CaseName:     pbutil.EncodeCaseName(caseName),
	})
}

func structuredDetailTestID(t *runtests.TestDetails) string {
	target := resultdb.DetermineSubInvocationTarget(t)
	caseName, ok := resultdb.BundledStructuredDetailCaseName(target, t)
	if !ok {
		return ""
	}
	return encodeStructuredTestID(target.ModuleName, target.ModuleScheme, "", "", caseName)
}

func structuredCaseTestID(target resultdb.SubInvocationTarget, scheme string, t *runtests.TestDetails, tc *runtests.TestCaseResult) string {
	coarseName, fineName, caseName, ok := resultdb.BundledStructuredCaseFields(target, scheme, t, tc)
	if !ok {
		return ""
	}
	return encodeStructuredTestID(target.ModuleName, target.ModuleScheme, coarseName, fineName, caseName)
}

// collectFailedTargetsAndTestIDs returns the in-scope failing test targets and
// their deduplicated ResultDB test IDs. Targets with any run matching
// shouldExcludeTarget are excluded across all attempts.
func collectFailedTargetsAndTestIDs(tests []runtests.TestDetails) (map[string]bool, []string) {
	excludedTargets := make(map[string]bool)
	idsByTarget := make(map[string][]string)

	addValidID := func(target, id string) {
		if id != "" && pbutil.ValidateTestID(id, pbutil.DefaultTestIDLimitCallback) == nil {
			idsByTarget[target] = append(idsByTarget[target], id)
		}
	}

	for i := range tests {
		t := &tests[i]
		if shouldExcludeTarget(t) {
			excludedTargets[t.Name] = true
			delete(idsByTarget, t.Name)
			continue
		}
		if excludedTargets[t.Name] || !isExonerableStatus(t.Status) {
			continue
		}
		// TODO(b/527958872): Drop legacy flat IDs (t.Name and LegacyTestCaseID)
		// once structured test IDs are fully rolled out in ResultDB. Sending
		// both IDs doubles the number of variants queried across 100-variant
		// QueryStability batches.
		if len(t.Cases) == 0 {
			addValidID(t.Name, structuredDetailTestID(t))
			addValidID(t.Name, t.Name)
			continue
		}
		scheme := resultdb.DetermineScheme(t)
		target := resultdb.DetermineSubInvocationTarget(t)
		for j := range t.Cases {
			tc := &t.Cases[j]
			if caseIsInScope(tc) {
				addValidID(t.Name, structuredCaseTestID(target, scheme, t, tc))
				addValidID(t.Name, resultdb.LegacyTestCaseIDForCase(t, tc))
			}
		}
	}

	failedTargets := make(map[string]bool)
	var testIDs []string
	seenIDs := make(map[string]bool)
	for name, ids := range idsByTarget {
		failedTargets[name] = true
		for _, id := range ids {
			if !seenIDs[id] {
				seenIDs[id] = true
				testIDs = append(testIDs, id)
			}
		}
	}
	return failedTargets, testIDs
}

func defaultRunRdbRPC(ctx context.Context, host string, reqBytes []byte) ([]byte, error) {
	if host == "" {
		return nil, fmt.Errorf("luci_analysis_host is empty")
	}
	cmd := exec.CommandContext(ctx, "rdb", "rpc", "-host", host, "luci.analysis.v1.TestVariants", "QueryStability")
	cmd.Stdin = bytes.NewReader(reqBytes)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		return nil, fmt.Errorf("running rdb rpc: %w (stderr: %s)", err, strings.TrimSpace(stderr.String()))
	}
	return stdout.Bytes(), nil
}

type stabilityResult struct {
	analyses map[string]*analysispb.TestVariantStabilityAnalysis
	criteria *analysispb.TestStabilityCriteria
}

func queryStability(ctx context.Context, cfg *ExonerationConfig, testIDs []string) (*stabilityResult, error) {
	sources := &analysispb.Sources{
		Changelists: cfg.Changelists,
	}
	if cfg.GitilesCommit != nil {
		sources.BaseSources = &analysispb.Sources_GitilesCommit{
			GitilesCommit: cfg.GitilesCommit,
		}
	}

	var variant *analysispb.Variant
	if len(cfg.Variant) > 0 {
		variant = &analysispb.Variant{Def: cfg.Variant}
	}

	runRPC := cfg.RunRdbRPC
	if runRPC == nil {
		runRPC = defaultRunRdbRPC
	}

	res := &stabilityResult{
		analyses: make(map[string]*analysispb.TestVariantStabilityAnalysis, len(testIDs)),
	}
	for batchIDs := range slices.Chunk(testIDs, maxStabilityBatchSize) {
		positions := make([]*analysispb.QueryTestVariantStabilityRequest_TestVariantPosition, len(batchIDs))
		for i, id := range batchIDs {
			positions[i] = &analysispb.QueryTestVariantStabilityRequest_TestVariantPosition{
				TestId:  id,
				Variant: variant,
				Sources: sources,
			}
		}

		reqBytes, err := protojson.Marshal(&analysispb.QueryTestVariantStabilityRequest{
			Project:      cfg.Project,
			TestVariants: positions,
		})
		if err != nil {
			return nil, fmt.Errorf("marshaling QueryStability request: %w", err)
		}
		if len(reqBytes) > maxStabilityRequestBytes {
			return nil, fmt.Errorf("QueryStability request size %d bytes exceeds %d byte limit", len(reqBytes), maxStabilityRequestBytes)
		}

		rpcCtx, cancelRPC := context.WithTimeout(ctx, defaultRPCTimeout)
		respBytes, err := runRPC(rpcCtx, cfg.LUCIAnalysisHost, reqBytes)
		cancelRPC()
		if err != nil {
			return nil, err
		}

		var parsed analysispb.QueryTestVariantStabilityResponse
		if err := (protojson.UnmarshalOptions{DiscardUnknown: true}).Unmarshal(respBytes, &parsed); err != nil {
			return nil, fmt.Errorf("unmarshaling QueryStability response: %w", err)
		}

		if res.criteria == nil && parsed.GetCriteria() != nil {
			res.criteria = parsed.GetCriteria()
		}
		for _, tv := range parsed.GetTestVariants() {
			if tv.GetTestId() != "" {
				res.analyses[tv.GetTestId()] = tv
			}
		}
	}
	return res, nil
}

func maxStabilityPosition(tv *analysispb.TestVariantStabilityAnalysis) int64 {
	var maxPos int64
	if fr := tv.GetFailureRate(); fr != nil {
		for _, rv := range fr.GetRecentVerdicts() {
			if rv.GetPosition() > maxPos {
				maxPos = rv.GetPosition()
			}
		}
	}
	if fl := tv.GetFlakeRate(); fl != nil {
		if fl.GetEndPosition() > maxPos {
			maxPos = fl.GetEndPosition()
		}
		for _, ex := range fl.GetFlakeExamples() {
			if ex.GetPosition() > maxPos {
				maxPos = ex.GetPosition()
			}
		}
	}
	return maxPos
}

func orderByFreshness(structuredTV, legacyTV *analysispb.TestVariantStabilityAnalysis) (newer, older *analysispb.TestVariantStabilityAnalysis, olderPos int64) {
	structPos := maxStabilityPosition(structuredTV)
	legacyPos := maxStabilityPosition(legacyTV)
	if structuredTV == nil || (legacyTV != nil && legacyPos > structPos) {
		return legacyTV, structuredTV, structPos
	}
	return structuredTV, legacyTV, legacyPos
}

func recentVerdictsAfter(tv *analysispb.TestVariantStabilityAnalysis, minPosition int64) int32 {
	var count int32
	for _, rv := range tv.GetFailureRate().GetRecentVerdicts() {
		if rv.GetPosition() > minPosition {
			count++
		}
	}
	return count
}

func pickFailureRate(newer, older *analysispb.TestVariantStabilityAnalysis, olderPos int64) *analysispb.TestVariantStabilityAnalysis_FailureRate {
	if older.GetFailureRate() == nil || newer.GetFailureRate().GetIsMet() || recentVerdictsAfter(newer, olderPos) >= minFreshFailureVerdicts {
		return newer.GetFailureRate()
	}
	return older.GetFailureRate()
}

func pickFlakeRate(newer, older *analysispb.TestVariantStabilityAnalysis, olderPos int64, criteria *analysispb.TestStabilityCriteria) *analysispb.TestVariantStabilityAnalysis_FlakeRate {
	if older.GetFlakeRate() == nil || newer.GetFlakeRate().GetIsMet() {
		return newer.GetFlakeRate()
	}
	minWindow := criteria.GetFlakeRate().GetMinWindow()
	if minWindow <= 0 {
		minWindow = defaultFlakeMinWindow
	}
	if newer.GetFlakeRate().GetTotalVerdicts() >= minWindow &&
		recentVerdictsAfter(newer, olderPos) >= minFreshFailureVerdicts {
		return newer.GetFlakeRate()
	}
	return older.GetFlakeRate()
}

type stabilityVerdict struct {
	analysis   *analysispb.TestVariantStabilityAnalysis
	idSource   string
	ciEvidence bool
}

func hasCIFailureEvidence(fr *analysispb.TestVariantStabilityAnalysis_FailureRate) bool {
	for _, rv := range fr.GetRecentVerdicts() {
		if rv.GetUnexpectedRuns() > 0 && len(rv.GetChangelists()) == 0 {
			return true
		}
	}
	return false
}

func hasCIFlakeEvidence(fl *analysispb.TestVariantStabilityAnalysis_FlakeRate) bool {
	for _, ex := range fl.GetFlakeExamples() {
		if len(ex.GetChangelists()) == 0 {
			return true
		}
	}
	return false
}

func verdictSource(met, fromNewer bool, newerSrc, olderSrc string) string {
	if !met {
		return ""
	}
	if fromNewer {
		return newerSrc
	}
	return olderSrc
}

// resolveStabilityVerdict picks the fresher of structuredID and legacyID once
// it has sufficient newer history, evaluated independently for FailureRate and
// FlakeRate, and records which ID source and CI evidence backed the verdict.
func resolveStabilityVerdict(res *stabilityResult, structuredID, legacyID string) *stabilityVerdict {
	if res == nil || len(res.analyses) == 0 {
		return nil
	}
	var structuredTV, legacyTV *analysispb.TestVariantStabilityAnalysis
	if structuredID != "" {
		structuredTV = res.analyses[structuredID]
	}
	if legacyID != "" && legacyID != structuredID {
		legacyTV = res.analyses[legacyID]
	}
	if structuredTV == nil && legacyTV == nil {
		return nil
	}
	newer, older, olderPos := orderByFreshness(structuredTV, legacyTV)
	newerSrc, olderSrc := "structured", "legacy"
	if newer == legacyTV {
		newerSrc, olderSrc = "legacy", "structured"
	}

	fr := pickFailureRate(newer, older, olderPos)
	fl := pickFlakeRate(newer, older, olderPos, res.criteria)
	if !fr.GetIsMet() && !fl.GetIsMet() {
		return nil
	}

	frSrc := verdictSource(fr.GetIsMet(), fr == newer.GetFailureRate(), newerSrc, olderSrc)
	flSrc := verdictSource(fl.GetIsMet(), fl == newer.GetFlakeRate(), newerSrc, olderSrc)
	idSource := cmp.Or(frSrc, flSrc)
	if frSrc != "" && flSrc != "" && frSrc != flSrc {
		idSource = "mixed"
	}

	return &stabilityVerdict{
		analysis: &analysispb.TestVariantStabilityAnalysis{
			FailureRate: fr,
			FlakeRate:   fl,
		},
		idSource: idSource,
		// Check both RecentVerdicts and FlakeExamples so ci_evidence is true
		// whenever either picked window shows CI failure or CI flake activity,
		// even if the other criterion was what crossed IsMet.
		ciEvidence: hasCIFailureEvidence(fr) || hasCIFlakeEvidence(fl),
	}
}

// selectStabilityAnalysis picks the fresher of structuredID and legacyID once
// it has sufficient newer history, evaluated independently for FailureRate and
// FlakeRate.
func selectStabilityAnalysis(res *stabilityResult, structuredID, legacyID string) *analysispb.TestVariantStabilityAnalysis {
	if verdict := resolveStabilityVerdict(res, structuredID, legacyID); verdict != nil {
		return verdict.analysis
	}
	return nil
}

func exonerationExplanation(tv *analysispb.TestVariantStabilityAnalysis) string {
	failureMet := tv.GetFailureRate().GetIsMet()
	flakeMet := tv.GetFlakeRate().GetIsMet()
	switch {
	case failureMet && flakeMet:
		return "Exonerated by LUCI Analysis stability check (met failure_rate and flake_rate criteria)."
	case failureMet:
		return "Exonerated by LUCI Analysis stability check (met failure_rate criteria)."
	case flakeMet:
		return "Exonerated by LUCI Analysis stability check (met flake_rate criteria)."
	default:
		return ""
	}
}

func applyVerdict(dryRun bool, status *runtests.TestStatus, explanation *string, tags *[]build.TestTag, verdict *stabilityVerdict) {
	if dryRun {
		*tags = insertTestTag(*tags, exonerationDryRunTagKey, "true")
	} else {
		*status = runtests.TestExonerated
		*explanation = exonerationExplanation(verdict.analysis)
	}
	if verdict.analysis.GetFailureRate().GetIsMet() {
		*tags = insertTestTag(*tags, exonerationFailureRateTagKey, "true")
	}
	if verdict.analysis.GetFlakeRate().GetIsMet() {
		*tags = insertTestTag(*tags, exonerationFlakeRateTagKey, "true")
	}
	ciEvidence := "false"
	if verdict.ciEvidence {
		ciEvidence = "true"
	}
	*tags = insertTestTag(*tags, exonerationCIEvidenceTagKey, ciEvidence)
	if verdict.idSource != "" {
		*tags = insertTestTag(*tags, exonerationIDSourceTagKey, verdict.idSource)
	}
}

type caseVerdict struct {
	index   int
	verdict *stabilityVerdict
}

type targetEntryEval struct {
	testIndex       int
	detailVerdict   *stabilityVerdict
	caseVerdicts    []caseVerdict
	missedCaseIdxs  []int
	fullyExonerated bool
}

func evaluateTestEntry(testIndex int, t *runtests.TestDetails, stability *stabilityResult) targetEntryEval {
	if len(t.Cases) == 0 {
		verdict := resolveStabilityVerdict(stability, structuredDetailTestID(t), t.Name)
		return targetEntryEval{
			testIndex:       testIndex,
			detailVerdict:   verdict,
			fullyExonerated: verdict != nil,
		}
	}

	scheme := resultdb.DetermineScheme(t)
	target := resultdb.DetermineSubInvocationTarget(t)
	var caseVerdicts []caseVerdict
	var missedCaseIdxs []int
	remainingFailedCases := 0
	for j := range t.Cases {
		tc := &t.Cases[j]
		if tc.Status == runtests.TestPrecluded {
			// Keep the suite unexonerated so that precluded cases are retried.
			remainingFailedCases++
			continue
		}
		if !runtests.IsFailure(tc.Status) || tc.Status == runtests.TestExonerated {
			continue
		}
		if caseIsInScope(tc) {
			if verdict := resolveStabilityVerdict(stability, structuredCaseTestID(target, scheme, t, tc), resultdb.LegacyTestCaseIDForCase(t, tc)); verdict != nil {
				caseVerdicts = append(caseVerdicts, caseVerdict{index: j, verdict: verdict})
				continue
			}
			missedCaseIdxs = append(missedCaseIdxs, j)
		}
		remainingFailedCases++
	}
	return targetEntryEval{
		testIndex:       testIndex,
		caseVerdicts:    caseVerdicts,
		missedCaseIdxs:  missedCaseIdxs,
		fullyExonerated: len(caseVerdicts) > 0 && remainingFailedCases == 0,
	}
}

func markBlockedDryRun(t *runtests.TestDetails, eval targetEntryEval) {
	t.Tags = insertTestTag(t.Tags, exonerationDryRunTagKey, "false")
	for _, cv := range eval.caseVerdicts {
		t.Cases[cv.index].Tags = insertTestTag(t.Cases[cv.index].Tags, exonerationDryRunTagKey, "false")
	}
	for _, j := range eval.missedCaseIdxs {
		t.Cases[j].Tags = insertTestTag(t.Cases[j].Tags, exonerationDryRunTagKey, "false")
	}
}

func applyStabilityVerdicts(dryRun bool, tests []runtests.TestDetails, failedTargets map[string]bool, stability *stabilityResult) {
	var evals []targetEntryEval
	entryCount := make(map[string]int)
	hasUnexoneratedEntry := make(map[string]bool)

	for i := range tests {
		t := &tests[i]
		if !failedTargets[t.Name] || !isExonerableStatus(t.Status) {
			continue
		}
		eval := evaluateTestEntry(i, t, stability)
		evals = append(evals, eval)
		if !eval.fullyExonerated {
			hasUnexoneratedEntry[t.Name] = true
		}
		entryCount[t.Name]++
	}

	for _, eval := range evals {
		t := &tests[eval.testIndex]
		// If the same target ran multiple failing times in one shard (e.g.
		// in-task re-execution or separate cases vs setup_class), require every
		// failing entry to qualify before marking any entry EXONERATED; otherwise
		// recipe_modules/testing/api.py's terminal-result check on the last entry
		// would mask earlier unexonerated failures.
		if entryCount[t.Name] > 1 && hasUnexoneratedEntry[t.Name] {
			if dryRun {
				markBlockedDryRun(t, eval)
			}
			continue
		}

		if len(t.Cases) == 0 {
			if eval.detailVerdict != nil {
				applyVerdict(dryRun, &t.Status, &t.ExonerationExplanation, &t.Tags, eval.detailVerdict)
			} else if dryRun {
				t.Tags = insertTestTag(t.Tags, exonerationDryRunTagKey, "false")
			}
			continue
		}

		for _, cv := range eval.caseVerdicts {
			tc := &t.Cases[cv.index]
			applyVerdict(dryRun, &tc.Status, &tc.ExonerationExplanation, &tc.Tags, cv.verdict)
		}
		if dryRun {
			for _, j := range eval.missedCaseIdxs {
				t.Cases[j].Tags = insertTestTag(t.Cases[j].Tags, exonerationDryRunTagKey, "false")
			}
		}

		if eval.fullyExonerated {
			if dryRun {
				t.Tags = insertTestTag(t.Tags, exonerationDryRunTagKey, "true")
			} else {
				t.Status = runtests.TestExonerated
				t.ExonerationExplanation = suiteExonerationExplanation
			}
		} else if dryRun {
			t.Tags = insertTestTag(t.Tags, exonerationDryRunTagKey, "false")
		}
	}
}

func insertTestTag(tags []build.TestTag, key, value string) []build.TestTag {
	for i := range tags {
		if tags[i].Key == key {
			tags[i].Value = value
			return tags
		}
	}
	return append(tags, build.TestTag{Key: key, Value: value})
}
