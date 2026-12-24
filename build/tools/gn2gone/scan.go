// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package gn2gone

import (
	"fmt"
	"path"
	"slices"
	"sort"
	"strings"
)

// State is the outcome for one sentinel directory.
type State string

const (
	// StateReady: nothing in GN references the synced targets, except test
	// groups whose tests are also run through a `bazel_test_suite()`.
	StateReady State = "READY"
	// StateEmptySentinel: nothing is synced below the sentinel (e.g. every
	// rule in BUILD.bazel is `# @bazel2gn:skip`), so there's nothing to
	// unsync.
	StateEmptySentinel State = "EMPTY_SENTINEL"
	// StateBlockedDualTested: no GN consumers, but synced tests that GN test
	// groups run test code in another directory that GN still builds. Per the
	// dual-run decision (//docs/development/build/bazel_concepts/tests.md,
	// "Remove the GN copy with the library"), the GN test copies go away
	// together with the GN copy of the code under test, not before.
	StateBlockedDualTested State = "BLOCKED_DUAL_TESTED"
	// StateBlockedTestsUnwired: no GN consumers, but some synced tests that
	// GN test groups run are not reachable from any `bazel_test_suite()`, or
	// a synced test group is how GN reaches hand-written GN targets, so
	// unsyncing would silently drop them from CQ.
	StateBlockedTestsUnwired State = "BLOCKED_TESTS_UNWIRED"
	// StateBlocked: GN still references synced targets.
	StateBlocked State = "BLOCKED"
)

// Mode is the edit that unsyncs a READY directory.
type Mode string

const (
	// ModeDeleteBuildGN: nothing but imports, asserts, and test groups would
	// remain above the sentinel, so BUILD.gn is deleted.
	ModeDeleteBuildGN Mode = "DELETE_BUILD_GN"
	// ModeStripBelowSentinel: hand-written targets remain above the
	// sentinel, so only the sentinel and what's below it are removed.
	ModeStripBelowSentinel Mode = "STRIP_BELOW_SENTINEL"
)

// Reference is a GN reference reported to users.
type Reference struct {
	File string `json:"file"`
	Line int    `json:"line"`
	// Column is the 1-based column of the string literal.
	Column int `json:"column"`
	// Enclosing is `<template>("<name>")` of the enclosing target, or "".
	Enclosing string `json:"enclosing,omitempty"`
	Attr      string `json:"attr,omitempty"`
	Literal   string `json:"literal"`
	// Target is the matched synced target, or "" if the reference may point
	// at any target in the directory.
	Target string `json:"target,omitempty"`
	How    How    `json:"how"`
	Tier   Tier   `json:"tier"`
	// FromSentinelDir is set when the reference is itself below the sentinel
	// of another directory, i.e. that directory must be unsynced first.
	FromSentinelDir string `json:"from_sentinel_dir,omitempty"`
	// DeadGN, DeadVia, and Confidence are set by Query on blockers whose source
	// is dead GN code (directly or through dead synced directories); they
	// mirror the fields on DirReport and are omitted for live references and
	// test-group cleanup entries.
	DeadGN     []DeadTarget `json:"dead_gn,omitempty"`
	DeadVia    []string     `json:"dead_via,omitempty"`
	Confidence Confidence   `json:"confidence,omitempty"`
	// lit is the referencing string literal.
	lit *Literal
}

func (r Reference) String() string {
	var sb strings.Builder
	fmt.Fprintf(&sb, "%s:%d", r.File, r.Line)
	if r.Enclosing != "" {
		fmt.Fprintf(&sb, " %s", r.Enclosing)
	}
	if r.Attr != "" {
		fmt.Fprintf(&sb, " %s", r.Attr)
	}
	fmt.Fprintf(&sb, " %q", r.Literal)
	if r.Target != "" {
		fmt.Fprintf(&sb, " -> :%s", r.Target)
	} else {
		sb.WriteString(" -> (any target)")
	}
	if r.How != HowAbsolute && r.How != HowLocal && r.How != HowRelative {
		fmt.Fprintf(&sb, " [%s]", r.How)
	} else if r.Tier == TierPrefix {
		sb.WriteString(" [subtarget]")
	}
	if r.FromSentinelDir != "" {
		fmt.Fprintf(&sb, " (synced in //%s)", r.FromSentinelDir)
	}
	if len(r.DeadGN) > 0 {
		dead := make([]string, len(r.DeadGN))
		for i, d := range r.DeadGN {
			dead[i] = d.String()
		}
		fmt.Fprintf(&sb, " [dead GN, %s: %s", r.Confidence, strings.Join(dead, ", "))
		if len(r.DeadVia) > 0 {
			fmt.Fprintf(&sb, "; via %s", strings.Join(r.DeadVia, ", "))
		}
		sb.WriteByte(']')
	}
	return sb.String()
}

// DirReport is the result for one sentinel directory.
type DirReport struct {
	Dir   string `json:"dir"`
	State State  `json:"state"`
	// Mode is set for READY directories.
	Mode Mode `json:"mode,omitempty"`
	// Blockers are GN references to synced targets.
	Blockers []Reference `json:"blockers,omitempty"`
	// Cleanup are test group entries that unsyncing removes.
	Cleanup []Reference `json:"cleanup,omitempty"`
	// UnwiredTests are synced tests run by GN test groups but not reachable
	// from any `bazel_test_suite()`, and GN-only targets that GN reaches only
	// through a synced test group ("<label> (GN-only, via :<group>)").
	UnwiredTests []string `json:"unwired_tests,omitempty"`
	// UnderTest are GN-built targets (synced or hand-written) that this
	// directory's synced tests test (BLOCKED_DUAL_TESTED).
	UnderTest []string `json:"under_test,omitempty"`
	// Unit lists the other directories of a READY cycle unit: synced
	// directories blocked only by each other's synced sections, which must
	// be unsynced together.
	Unit []string `json:"unit,omitempty"`
	// DeadGN (BLOCKED_BY_DEAD_GN) are the dead hand-written targets on the
	// directory's blocker chains, and DeadVia the synced directories on them.
	DeadGN  []DeadTarget `json:"dead_gn,omitempty"`
	DeadVia []string     `json:"dead_via,omitempty"`
	// Confidence (BLOCKED_BY_DEAD_GN) is the lowest confidence of DeadGN.
	Confidence Confidence `json:"confidence,omitempty"`
	// GlueInBazel (reported by `scan` by default; disabled with `--follow=false`)
	// lists the directory's own above-sentinel targets that are its only
	// blockers, when BUILD.bazel defines them all.
	GlueInBazel []GlueTarget `json:"glue_in_bazel,omitempty"`
}

// Index is the result of parsing and resolving the whole tree.
type Index struct {
	Root     string
	Files    []*FileIndex
	Resolver *Resolver
	Wiring   *TestWiring
	// Refs are all resolved references, grouped by sentinel directory.
	Refs map[string][]Ref
	// Sentinel holds the index of each sentinel directory's BUILD.gn.
	Sentinel map[string]*FileIndex
	// byDir indexes every BUILD.gn by directory; built lazily by buildFile.
	byDir map[string]*FileIndex
}

// BuildIndex resolves every string literal in `files`.
func BuildIndex(root string, files []*FileIndex) *Index {
	idx := &Index{
		Root:     root,
		Files:    files,
		Resolver: NewResolver(files),
		Refs:     map[string][]Ref{},
		Sentinel: map[string]*FileIndex{},
	}
	for _, fi := range files {
		if fi.IsSentinelFile() && path.Base(fi.Path) == "BUILD.gn" {
			idx.Sentinel[fi.Dir()] = fi
		}
		for _, l := range fi.Literals {
			// Bazel labels look like GN labels but GN never resolves them, so
			// they are not references at all (see IsBazelLabel).
			if IsBazelLabel(l) {
				continue
			}
			for _, ref := range idx.Resolver.Resolve(l) {
				idx.Refs[ref.Dir] = append(idx.Refs[ref.Dir], ref)
			}
		}
	}
	idx.Wiring = NewTestWiring(root, files)
	return idx
}

func enclosing(t *Target) string {
	if t == nil {
		return ""
	}
	if t.Name == "" {
		return t.Template + "(...)"
	}
	return fmt.Sprintf("%s(%q)", t.Template, t.Name)
}

func (idx *Index) toReference(r Ref) Reference {
	ref := Reference{
		File:      r.Lit.File,
		Line:      r.Lit.Line,
		Column:    r.Lit.Column,
		Enclosing: enclosing(r.Lit.Target),
		Attr:      r.Lit.Attr,
		Literal:   r.Lit.Value,
		Target:    r.Target,
		How:       r.How,
		Tier:      r.Tier,
	}
	if r.Lit.Region == RegionBelow {
		ref.FromSentinelDir = path.Dir(r.Lit.File)
	}
	ref.lit = r.Lit
	return ref
}

// IsBazelLabel reports whether `l` is assigned to an attribute whose values
// are Bazel labels rather than GN labels, e.g. `bazel_target` of
// `bazel_host_tool()` or `tests` of `bazel_test_suite()`. Such strings
// often look exactly like GN labels of synced targets, but GN never resolves
// them.
func IsBazelLabel(l *Literal) bool {
	switch l.Attr {
	case "bazel_target", "bazel_targets":
		return l.Target != nil
	case "host_tests", "target_tests", "tests", "exclude_tests":
		return l.Target != nil && l.Target.Template == "bazel_test_suite"
	}
	return false
}

var testGroupAttrs = map[string]bool{"testonly": true, "deps": true, "public_deps": true, "visibility": true}

// collectedGroups are `*-tests` group names whose entries something other
// than a test run collects: CTF release archives (`//sdk/ctf:
// package_archive_manifest` walks `ctf-tests`), bootfs images
// (`bootfs-tests`, e.g. in `//products/bringup`), the kernel image
// (`kernel-tests`), and phys boot tests (`phys-tests`). Wired Bazel tests
// don't replace those, so they aren't test groups.
var collectedGroups = map[string]bool{"ctf-tests": true, "bootfs-tests": true, "kernel-tests": true, "phys-tests": true}

// IsTestGroup reports whether `t` is a group that only aggregates tests:
// a `testonly` group named "tests", "*_tests", or "*-tests" (except
// collectedGroups) that sets nothing but `deps`, `public_deps` and
// `visibility`.
func IsTestGroup(t *Target) bool {
	if t == nil || t.Template != "group" || !t.TestOnly {
		return false
	}
	if t.Name != "tests" && !strings.HasSuffix(t.Name, "_tests") && (!strings.HasSuffix(t.Name, "-tests") || collectedGroups[t.Name]) {
		return false
	}
	for _, a := range t.Attrs {
		if !testGroupAttrs[a] {
			return false
		}
	}
	return true
}

func isTestTarget(t *Target) bool {
	if t == nil {
		return false
	}
	n := strings.ToLower(t.Name)
	return t.TestOnly || strings.Contains(strings.ToLower(t.Template), "test") ||
		strings.HasSuffix(n, "_test") || strings.HasSuffix(n, "_tests") ||
		strings.HasSuffix(n, "-test") || strings.HasSuffix(n, "-tests")
}

// isTestRef reports whether `r` points at a synced test: a test target, or a
// test subtarget such as `:foo_test` for `rustc_library("foo")` with
// `with_unit_tests = true`.
func (idx *Index) isTestRef(r Ref, sentinel *FileIndex) bool {
	if r.Tier == TierDir || r.Side != RegionBelow {
		return false
	}
	if isSubTestRef(r) {
		return true
	}
	return isTestTarget(sentinel.target(r.Target, RegionBelow))
}

// isTestGroupCleanup reports whether `r` (already known to hit a synced target
// in `sentinel`) is a hand-written test-group entry pointing at a synced test,
// which unsync removes rather than treating as a blocker.
func (idx *Index) isTestGroupCleanup(r Ref, sentinel *FileIndex) bool {
	return r.Lit.Region != RegionBelow && IsTestGroup(r.Lit.Target) && (r.Lit.Attr == "deps" || r.Lit.Attr == "public_deps") && idx.isTestRef(r, sentinel)
}

// isHostRef reports whether test group entry `r` runs a test on host: the
// label names the host toolchain (":foo_test($host_toolchain)"), or the test
// group or the synced test is defined in an `if (is_host)` block.
func isHostRef(r Ref, sentinel *FileIndex) bool {
	if strings.Contains(r.Lit.Value, "host_toolchain") || strings.Contains(r.Lit.Value, "toolchain:host") {
		return true
	}
	if r.Lit.Target != nil && r.Lit.Target.Condition == "is_host" {
		return true
	}
	if t := sentinel.target(r.Target, RegionBelow); t != nil && t.Condition == "is_host" {
		return true
	}
	return false
}

func (fi *FileIndex) target(name string, region Region) *Target {
	for _, t := range fi.Targets {
		if t.Name == name && t.Region == region {
			return t
		}
	}
	return nil
}

// Scan computes the report for one sentinel directory on its own. Cycle
// units are only found by ScanAll.
func (idx *Index) Scan(dir string) *DirReport {
	return idx.scan(dir, map[string]bool{dir: true})
}

// fromUnitBelow reports whether `l` is below the sentinel of a directory in
// `unit`, i.e. in a synced section that the unsync removes.
func fromUnitBelow(l *Literal, unit map[string]bool) bool {
	return l.Region == RegionBelow && unit[path.Dir(l.File)]
}

// scan computes the report for `dir` as a member of `unit` (which contains
// `dir`): the synced sections of every member are removed together, so
// references from them don't count.
func (idx *Index) scan(dir string, unit map[string]bool) *DirReport {
	rep := &DirReport{Dir: dir}
	sentinel := idx.Sentinel[dir]
	gnFile := path.Join(dir, "BUILD.gn")
	var synced int
	for _, t := range sentinel.Targets {
		if t.Region == RegionBelow {
			synced++
		}
	}
	if synced == 0 {
		rep.State = StateEmptySentinel
		return rep
	}

	type testRef struct {
		name string
		host bool
	}
	var testsToCheck []testRef
	seenTest := map[testRef]bool{}
	for _, r := range idx.Refs[dir] {
		if fromUnitBelow(r.Lit, unit) || !r.HitsSynced() {
			continue
		}
		// A reference from another directory's below-sentinel section is
		// always a blocker: bazel2gn owns that section and would regenerate
		// the entry, so that directory must be unsynced first.
		if idx.isTestGroupCleanup(r, sentinel) {
			rep.Cleanup = append(rep.Cleanup, idx.toReference(r))
			tr := testRef{r.RefName, isHostRef(r, sentinel)}
			if !seenTest[tr] {
				seenTest[tr] = true
				testsToCheck = append(testsToCheck, tr)
			}
			continue
		}
		rep.Blockers = append(rep.Blockers, idx.toReference(r))
	}
	sortRefs(rep.Blockers)
	if len(rep.Blockers) > 0 {
		rep.State = StateBlocked
		sortRefs(rep.Cleanup)
		return rep
	}

	if rep.UnderTest = idx.gnBuiltUnderTest(dir, sentinel, rep.Cleanup, unit); len(rep.UnderTest) > 0 {
		rep.State = StateBlockedDualTested
		sortRefs(rep.Cleanup)
		return rep
	}

	for _, tr := range testsToCheck {
		// A synced group (e.g. from a Bazel test_suite or alias) may be how GN
		// reaches hand-written GN tests elsewhere, or may transition internally
		// to host tests or overwritten synced tests.
		gnLeaves, syncedLeaves, allHost := idx.walkSyncedGroup(dir, tr.name, tr.host)
		for _, leaf := range gnLeaves {
			rep.UnwiredTests = append(rep.UnwiredTests, fmt.Sprintf("%s (GN-only, via :%s)", leaf, tr.name))
		}
		effectiveHost := tr.host || allHost
		if !idx.Wiring.Wired(dir, tr.name, effectiveHost) {
			name := tr.name
			if effectiveHost {
				name += " (host)"
			}
			rep.UnwiredTests = append(rep.UnwiredTests, name)
			continue
		}
		for _, sl := range syncedLeaves {
			if !idx.Wiring.Wired(sl.dir, sl.name, sl.host) {
				name := sl.name
				if sl.dir != dir {
					name = "//" + sl.dir + ":" + sl.name
				}
				if sl.host {
					name += " (host)"
				}
				rep.UnwiredTests = append(rep.UnwiredTests, name)
			}
		}
	}
	sort.Strings(rep.UnwiredTests)
	rep.UnwiredTests = slices.Compact(rep.UnwiredTests)
	if len(rep.UnwiredTests) > 0 {
		rep.State = StateBlockedTestsUnwired
		sortRefs(rep.Cleanup)
		return rep
	}

	rep.State = StateReady
	rep.Mode = idx.mode(dir, sentinel, unit)
	if rep.Mode == ModeDeleteBuildGN {
		// Deleting BUILD.gn also deletes the test groups above the sentinel,
		// so external test group references to them must go too.
		for _, r := range idx.Refs[dir] {
			if r.Side == RegionAbove && r.Lit.File != gnFile && !fromUnitBelow(r.Lit, unit) {
				rep.Cleanup = append(rep.Cleanup, idx.toReference(r))
			}
		}
	}
	sortRefs(rep.Cleanup)
	return rep
}

// gnBuiltUnderTest returns the GN-built targets that the synced tests (those
// behind `cleanup`, the test group entries in GN, and every synced test
// target) depend on, directly or through other synced targets in `dir`. A
// directory with its own library (a synced non-test library target, see
// isLibrary, that isn't private to the directory) is assumed to test that
// library and isn't checked. Otherwise, targets in an ancestor directory
// (//lib/foo for //lib/foo/tests) count as code under test, plus, for a
// directory with only test targets, a sibling directory (//a/foo for
// //a/foo-tests). That includes hand-written GN libraries: one above the
// sentinel in `dir` or a related sentinel directory, or one in a related
// directory bazel2gn doesn't sync. GN-built synced targets that the tests
// reach in a descendant directory count too (see descendantUnderTest).
// Shared test frameworks such as gtest_main are dependencies, not the code
// being tested.
func (idx *Index) gnBuiltUnderTest(dir string, sentinel *FileIndex, cleanup []Reference, unit map[string]bool) []string {
	testOnly := true
	for _, t := range sentinel.Targets {
		if t.Region != RegionBelow || isTestTarget(t) {
			continue
		}
		// A `visibility = [ ":*" ]` library is test scaffolding, e.g. a
		// wrapper crate that exists to test a proc macro elsewhere.
		if isLibrary(t) {
			if !privateTarget(sentinel, t) {
				return nil
			}
			continue
		}
		testOnly = false
	}
	// Hand-written GN libraries the synced targets reference, by target.
	// The resolver only knows sentinel directories, so these are matched
	// separately (see handWrittenLibrary).
	handWritten := map[string][]string{}
	// Synced targets in `dir` and the references in their bodies.
	edges := idx.syncedEdges(sentinel, true, func(target string, l *Literal, attr string) {
		if label, ok := idx.handWrittenLibraryAttr(l, attr, dir, testOnly); ok {
			handWritten[target] = append(handWritten[target], label)
		}
	})
	// Start from the tests GN test groups run, and from every synced test
	// target: a synced test whose GN package is still `# @bazel2gn:skip`
	// (waiting to "Run in GN too") isn't in a GN test group yet, but its GN
	// copy must stay until the code under test leaves GN.
	var queue []string
	for _, c := range cleanup {
		if c.Target != "" {
			queue = append(queue, c.Target)
		}
	}
	for _, t := range sentinel.Targets {
		if t.Region == RegionBelow && t.Name != "" && isTestTarget(t) {
			queue = append(queue, t.Name)
		}
	}
	seen := map[string]bool{}
	found := map[string]bool{}
	var descStarts []Ref
	for len(queue) > 0 {
		name := queue[0]
		queue = queue[1:]
		if seen[name] {
			continue
		}
		seen[name] = true
		for _, label := range handWritten[name] {
			found[label] = true
		}
		for _, r := range edges[name] {
			switch {
			case r.Dir == dir && r.Side == RegionAbove:
				// A hand-written library next to the synced tests, e.g. a
				// `# @bazel2gn:skip` library kept in both build systems.
				// Ignore a private helper above the sentinel that only the
				// synced section uses.
				if t := sentinel.target(r.Target, RegionAbove); t != nil && isLibrary(t) && !isTestTarget(t) && !isSubTestRef(r) && (!privateTarget(sentinel, t) || idx.usedOutsideSynced(dir, t, unit)) {
					found["//"+dir+":"+r.Target] = true
				}
			case r.Dir == dir:
				if r.Target != "" {
					queue = append(queue, r.Target)
				}
			case strings.HasPrefix(r.Dir, dir+"/") && r.HitsSynced():
				descStarts = append(descStarts, r)
			case relatedDir(dir, r.Dir, testOnly) && r.Side == RegionAbove:
				if other := idx.Sentinel[r.Dir]; other != nil && !isSubTestRef(r) {
					if t := other.target(r.Target, RegionAbove); t != nil && !isTestTarget(t) && !privateTarget(other, t) {
						if isLibrary(t) {
							found["//"+r.Dir+":"+r.Target] = true
						} else if t.Template == "group" {
							for _, label := range idx.aboveGroupUnderTest(r.Dir, other, t, unit) {
								found[label] = true
							}
						}
					}
				}
			case relatedDir(dir, r.Dir, testOnly) && r.HitsSynced() && idx.builtByGN(r.Dir, unit):
				label := "//" + r.Dir
				if r.Target != "" {
					label += ":" + r.Target
				}
				found[label] = true
			}
		}
	}
	if len(descStarts) > 0 {
		for _, label := range idx.descendantUnderTest(dir, descStarts, unit) {
			found[label] = true
		}
	}
	var out []string
	for l := range found {
		out = append(out, l)
	}
	sort.Strings(out)
	return out
}

// syncedEdges returns the references in the body of each synced target in
// `fi`, by target name, including those through file-scope variables below
// the sentinel (e.g. `deps = _common_deps`). When `includeTestDeps` is false,
// `test_deps` attributes are skipped (for walking non-test build graphs). If
// `visit` isn't nil, it is called with each such literal and the attribute it
// is used through.
func (idx *Index) syncedEdges(fi *FileIndex, includeTestDeps bool, visit func(target string, l *Literal, attr string)) map[string][]Ref {
	edges := map[string][]Ref{}
	belowVars := map[string][]*Literal{}
	for _, l := range fi.Literals {
		if l.Region != RegionBelow || IsBazelLabel(l) {
			continue
		}
		if l.Target == nil {
			if l.Attr != "" && l.InnerAttr == "" {
				belowVars[l.Attr] = append(belowVars[l.Attr], l)
			}
			continue
		}
		if l.Target.Name == "" || l.Attr == "visibility" || l.Attr == "assert_no_deps" || (!includeTestDeps && l.Attr == "test_deps" && l.InnerAttr == "") {
			continue
		}
		edges[l.Target.Name] = append(edges[l.Target.Name], idx.Resolver.Resolve(l)...)
		if visit != nil {
			visit(l.Target.Name, l, l.Attr)
		}
	}
	for _, t := range fi.Targets {
		if t.Region != RegionBelow || t.Name == "" || len(t.AttrVars) == 0 {
			continue
		}
		type targetAttrVar struct {
			attr, name string
		}
		seenVar := map[targetAttrVar]bool{}
		for _, av := range t.AttrVars {
			if av.Attr == "visibility" || av.Attr == "assert_no_deps" || (!includeTestDeps && av.Attr == "test_deps") || IsBazelLabel(&Literal{Target: t, Attr: av.Attr}) {
				continue
			}
			vQueue := []string{av.Name}
			for len(vQueue) > 0 {
				vn := vQueue[0]
				vQueue = vQueue[1:]
				key := targetAttrVar{av.Attr, vn}
				if seenVar[key] {
					continue
				}
				seenVar[key] = true
				for _, l := range belowVars[vn] {
					edges[t.Name] = append(edges[t.Name], idx.Resolver.ResolveAs(l, t, av.Attr)...)
					if visit != nil {
						visit(t.Name, l, av.Attr)
					}
				}
				vQueue = append(vQueue, fi.BelowVarRefs[vn]...)
			}
		}
	}
	return edges
}

// isSubTestRef reports whether `r` names a test subtarget of a synced target,
// e.g. `:foo_test` for `rustc_library("foo")` with `with_unit_tests = true`.
// Such a test compiles the library's sources itself rather than depending on
// the library target.
func isSubTestRef(r Ref) bool {
	return r.Tier == TierPrefix && strings.Contains(r.RefName[len(r.Target):], "test")
}

// descendantUnderTest handles references `starts` from the synced tests of
// `dir` to synced targets in descendant sentinel directories (`//lib/foo/cpp`
// for `//lib/foo`). Unlike an ancestor, a descendant is matched per target: it
// often holds test helpers (a testonly source_set of unit tests) next to
// unrelated GN-built code. The walk follows synced edges across descendant
// directories of `dir`, evaluating `gnBuiltSynced` per directory, and returns
// every non-test synced target reached that GN builds. A reference that names
// no target seeds the walk with every synced target in that descendant.
func (idx *Index) descendantUnderTest(dir string, starts []Ref, unit map[string]bool) []string {
	type node struct {
		dir, name string
	}
	var queue []node
	enqueue := func(r Ref) {
		fi := idx.Sentinel[r.Dir]
		if fi == nil {
			return
		}
		if r.Target != "" {
			queue = append(queue, node{r.Dir, r.Target})
			return
		}
		for _, t := range fi.Targets {
			if t.Region == RegionBelow && t.Name != "" {
				queue = append(queue, node{r.Dir, t.Name})
			}
		}
	}
	for _, r := range starts {
		enqueue(r)
	}

	edgesByDir := map[string]map[string][]Ref{}
	builtByDir := map[string]map[string]bool{}
	var out []string
	seen := map[node]bool{}
	for len(queue) > 0 {
		cur := queue[0]
		queue = queue[1:]
		if seen[cur] {
			continue
		}
		seen[cur] = true
		edges, ok := edgesByDir[cur.dir]
		if !ok {
			fi := idx.Sentinel[cur.dir]
			edges = idx.syncedEdges(fi, true, nil)
			edgesByDir[cur.dir] = edges
			builtByDir[cur.dir] = idx.gnBuiltSynced(cur.dir, unit, fi)
		}
		if builtByDir[cur.dir][cur.name] {
			out = append(out, "//"+cur.dir+":"+cur.name)
		}
		for _, r2 := range edges[cur.name] {
			if r2.HitsSynced() && strings.HasPrefix(r2.Dir, dir+"/") {
				enqueue(r2)
			}
		}
	}
	return out
}

// gnBuiltSynced returns the non-test synced targets of sentinel directory
// `other` (with index `fi`) that GN builds: those referenced from anywhere
// other than the synced sections of `other` and of the directories in
// `unit`, plus every non-test synced target in `other` they reach through
// non-test synced edges.
// References from test or testonly targets, from `test_deps` / `visibility` /
// `assert_no_deps`, or through test targets don't count: code GN builds only
// for tests isn't GN-built code under test, and counting it would let a parent
// and child test directory block each other. A test subtarget reference (see
// isSubTestRef) doesn't build its library either. A reference that names no
// target (a dynamic label or a bare directory outside deps) may build any
// non-test synced target in `other`, so all of them count.
func (idx *Index) gnBuiltSynced(other string, unit map[string]bool, fi *FileIndex) map[string]bool {
	built := map[string]bool{}
	if unit[other] {
		// A unit member's synced targets leave GN with the unit.
		return built
	}
	otherGN := path.Join(other, "BUILD.gn")
	var queue []string
	for _, r := range idx.Refs[other] {
		if !r.HitsSynced() || isSubTestRef(r) || isTestTarget(r.Lit.Target) {
			continue
		}
		if r.Lit.Target != nil && r.Lit.InnerAttr == "" && (r.Lit.Attr == "test_deps" || r.Lit.Attr == "visibility" || r.Lit.Attr == "assert_no_deps") {
			continue
		}
		if r.Lit.Region == RegionBelow && (r.Lit.File == otherGN || unit[path.Dir(r.Lit.File)]) {
			continue
		}
		if r.Target == "" {
			for _, t := range fi.Targets {
				if t.Region == RegionBelow && t.Name != "" && !isTestTarget(t) {
					built[t.Name] = true
				}
			}
			return built
		}
		queue = append(queue, r.Target)
	}
	if len(queue) == 0 {
		return built
	}
	edges := idx.syncedEdges(fi, false, nil)
	for len(queue) > 0 {
		name := queue[0]
		queue = queue[1:]
		t := fi.target(name, RegionBelow)
		if built[name] || t == nil || isTestTarget(t) {
			continue
		}
		built[name] = true
		for _, r2 := range edges[name] {
			if r2.Dir == other && r2.Side == RegionBelow && r2.Target != "" && !isSubTestRef(r2) {
				queue = append(queue, r2.Target)
			}
		}
	}
	return built
}

// usedOutsideSynced reports whether RegionAbove target `t` in `dir` is
// referenced from anywhere other than the synced sections of the directories
// in `unit` (which contains `dir`).
func (idx *Index) usedOutsideSynced(dir string, t *Target, unit map[string]bool) bool {
	for _, r := range idx.Refs[dir] {
		if r.Target == t.Name && r.Side == RegionAbove && !fromUnitBelow(r.Lit, unit) && r.Lit.Target != t {
			return true
		}
	}
	return false
}

// aboveGroupUnderTest follows non-test, non-private RegionAbove `group` target
// `root` in related sentinel directory `otherDir` across `deps` and
// `public_deps`, returning GN-built targets in `otherDir` that it reaches.
// References from the synced sections in `unit` don't count.
func (idx *Index) aboveGroupUnderTest(otherDir string, other *FileIndex, root *Target, unit map[string]bool) []string {
	walked := map[*Target]bool{root: true}
	gQueue := []*Target{root}
	var out []string
	var syncedRefs []Ref
	for len(gQueue) > 0 {
		g := gQueue[0]
		gQueue = gQueue[1:]
		for _, l := range other.Literals {
			if l.Target != g || (l.Attr != "deps" && l.Attr != "public_deps") || l.InnerAttr != "" || IsBazelLabel(l) {
				continue
			}
			for _, r2 := range idx.Resolver.Resolve(l) {
				if r2.Dir != otherDir {
					continue
				}
				subTest := isSubTestRef(r2)
				if r2.Side == RegionAbove {
					t2 := other.target(r2.Target, RegionAbove)
					if t2 == nil || isTestTarget(t2) || subTest || privateTarget(other, t2) {
						continue
					}
					if isLibrary(t2) {
						out = append(out, "//"+otherDir+":"+r2.Target)
					} else if t2.Template == "group" && !walked[t2] {
						walked[t2] = true
						gQueue = append(gQueue, t2)
					}
				} else if r2.HitsSynced() && !subTest && (r2.Target == "" || !isTestTarget(other.target(r2.Target, RegionBelow))) {
					syncedRefs = append(syncedRefs, r2)
				}
			}
		}
	}
	if len(syncedRefs) > 0 && idx.builtByGNOutsideGroups(otherDir, other, walked, unit) {
		for _, r2 := range syncedRefs {
			label := "//" + otherDir
			if r2.Target != "" {
				label += ":" + r2.Target
			}
			out = append(out, label)
		}
	}
	return out
}

func (idx *Index) builtByGNOutsideGroups(otherDir string, other *FileIndex, walked map[*Target]bool, unit map[string]bool) bool {
	if unit[otherDir] {
		// A unit member's synced targets leave GN with the unit.
		return false
	}
	for _, ref := range idx.Refs[otherDir] {
		if ref.Lit.Region == RegionBelow && (ref.Lit.File == other.Path || unit[path.Dir(ref.Lit.File)]) {
			continue
		}
		if ref.Lit.File == other.Path && walked[ref.Lit.Target] {
			continue
		}
		if ref.HitsSynced() {
			return true
		}
		if ref.Side == RegionAbove {
			if g := other.target(ref.Target, RegionAbove); g != nil && walked[g] {
				return true
			}
		}
	}
	return false
}

// handWrittenLibraryAttr reports whether `l` (used via target attribute `attr`
// in the synced section of `dir`) names a library defined in a BUILD.gn that
// bazel2gn doesn't sync, in an ancestor directory of `dir` (or a sibling /
// Zircon ulib pair, if `siblings`). Such a library is GN-built by definition,
// so per the dual-run decision its tests keep running in GN.
func (idx *Index) handWrittenLibraryAttr(l *Literal, attr, dir string, siblings bool) (string, bool) {
	switch attr {
	case "deps", "public_deps", "proc_macro_deps", "test_deps", "non_rust_deps", "link_deps", "args_deps", "plugin_deps", "fidls", "sdk_deps", "non_sdk_deps", "source_deps":
		if l.InnerAttr != "" {
			return "", false
		}
	default:
		return "", false
	}
	d, name, ok := idx.plainLabel(l, dir)
	if !ok || d == dir || idx.Resolver.IsSentinelDir(d) || !relatedDir(dir, d, siblings) {
		return "", false
	}
	fi := idx.buildFile(d)
	if fi == nil {
		return "", false
	}
	t := externalTarget(fi, name)
	if t != nil && isLibrary(t) && !isTestTarget(t) && !privateTarget(fi, t) {
		if d == "" {
			return "//:" + t.Name, true
		}
		return "//" + d + ":" + t.Name, true
	}
	return "", false
}

// externalTarget matches `name` against RegionExternal targets in `fi`,
// either exactly or as a `<target>_*` / `<target>-*` / `<target>.*` non-test
// subtarget (e.g. `:foo_cpp` for `fidl("foo")`).
func externalTarget(fi *FileIndex, name string) *Target {
	if t := fi.target(name, RegionExternal); t != nil {
		return t
	}
	var best *Target
	for _, t := range fi.Targets {
		if t.Region != RegionExternal || t.Name == "" {
			continue
		}
		if len(name) > len(t.Name) && strings.HasPrefix(name, t.Name) && strings.ContainsRune("_-.", rune(name[len(t.Name)])) {
			if strings.Contains(name[len(t.Name):], "test") {
				continue
			}
			if best == nil || len(t.Name) > len(best.Name) {
				best = t
			}
		}
	}
	return best
}

// buildFile returns the index of `dir`/BUILD.gn, or nil.
func (idx *Index) buildFile(dir string) *FileIndex {
	if dir == "" {
		dir = "."
	}
	if idx.byDir == nil {
		idx.byDir = map[string]*FileIndex{}
		for _, fi := range idx.Files {
			if path.Base(fi.Path) == "BUILD.gn" {
				idx.byDir[fi.Dir()] = fi
			}
		}
	}
	return idx.byDir[dir]
}

// plainLabel splits a literal label without dynamic parts into its directory
// and target name (with `d == ""` for root `//:target` labels), resolving
// relative labels against `srcDir` and `//.gn` variables.
func (idx *Index) plainLabel(l *Literal, srcDir string) (string, string, bool) {
	if l.InConcat || (l.Suffix && !strings.HasPrefix(l.Value, "//")) {
		return "", "", false
	}
	if srcDir == "." {
		srcDir = ""
	}
	s := stripToolchain(l.Value)
	if s == "" || strings.ContainsAny(s, " \t") {
		return "", "", false
	}
	if m := leadingVarRE.FindStringSubmatch(s); m != nil {
		if v, ok := idx.Resolver.vars[m[1]]; ok {
			v = strings.TrimSuffix(v, "/")
			rest := strings.TrimPrefix(m[2], "/")
			if v == "" || v == "/" {
				s = "//" + rest
			} else {
				s = v + "/" + rest
			}
		}
	}
	if strings.Contains(s, "$") || !labelChars.MatchString(s) {
		return "", "", false
	}
	var d, name string
	var hasColon bool
	switch {
	case strings.HasPrefix(s, "//"):
		d, name, hasColon = strings.Cut(s[2:], ":")
	case l.Region == RegionDotGN:
		return "", "", false
	case strings.HasPrefix(s, ":"):
		d, name, hasColon = srcDir, s[1:], true
	case strings.HasPrefix(s, "/"):
		return "", "", false
	default:
		d, name, hasColon = strings.Cut(s, ":")
		d = path.Join(srcDir, d)
	}
	d = path.Clean(strings.TrimSuffix(d, "/"))
	if d == ".." || strings.HasPrefix(d, "../") {
		return "", "", false
	}
	if !hasColon {
		if d == "." {
			return "", "", false
		}
		name = path.Base(d)
	} else if d == "." {
		d = ""
	}
	if name == "" {
		return "", "", false
	}
	return d, name, true
}

type syncedTestLeaf struct {
	dir  string
	name string
	host bool
}

// walkSyncedGroup walks synced `group` target `dir:name` and any synced groups
// it lists (across sentinel directories), returning:
//   - gnLeaves: entries that may name GN-only targets (above-sentinel,
//     non-sentinel, opaque/dynamic, or unmatched labels),
//   - syncedLeaves: `RegionBelow` non-group targets reached with propagated
//     host mode, and
//   - allHost: whether `dir:name` is a synced group whose GN edges all
//     transition to host.
func (idx *Index) walkSyncedGroup(dir, name string, host bool) ([]string, []syncedTestLeaf, bool) {
	var gnLeaves []string
	var syncedLeaves []syncedTestLeaf
	seenStep := map[syncedTestLeaf]bool{}
	seenGroupGN := map[string]bool{}
	seenLeaf := map[syncedTestLeaf]bool{}

	var visit func(gDir, gName string, gHost bool)
	visit = func(gDir, gName string, gHost bool) {
		step := syncedTestLeaf{gDir, gName, gHost}
		if seenStep[step] {
			return
		}
		seenStep[step] = true
		sentinel := idx.Sentinel[gDir]
		if sentinel == nil {
			return
		}
		t := sentinel.target(gName, RegionBelow)
		if t == nil || t.Template != "group" {
			return
		}
		gKey := gDir + ":" + gName
		firstVisit := !seenGroupGN[gKey]
		seenGroupGN[gKey] = true
		if firstVisit && t.OpaqueDeps {
			gnLeaves = append(gnLeaves, "//"+gDir+":"+gName)
		}
		for _, l := range sentinel.Literals {
			if l.Target != t || (l.Attr != "deps" && l.Attr != "public_deps") || l.InnerAttr != "" {
				continue
			}
			refs := idx.Resolver.Resolve(l)
			if len(refs) == 0 {
				if firstVisit && l.CallArgOf == "" && !l.InConcat {
					if _, _, ok := idx.plainLabel(l, gDir); ok || strings.Contains(l.Value, "$") {
						gnLeaves = append(gnLeaves, l.Value)
					}
				}
				continue
			}
			for _, r := range refs {
				if r.Side != RegionBelow {
					if firstVisit {
						gnLeaves = append(gnLeaves, l.Value)
					}
					continue
				}
				rSentinel := idx.Sentinel[r.Dir]
				if rSentinel == nil {
					if firstVisit {
						gnLeaves = append(gnLeaves, l.Value)
					}
					continue
				}
				edgeHost := gHost || isHostRef(r, rSentinel)
				ct := rSentinel.target(r.Target, RegionBelow)
				switch {
				case ct == nil:
					if firstVisit {
						gnLeaves = append(gnLeaves, l.Value)
					}
				case ct.Template == "group" && r.RefName == r.Target:
					visit(r.Dir, r.Target, edgeHost)
				default:
					leaf := syncedTestLeaf{r.Dir, r.RefName, edgeHost}
					if !seenLeaf[leaf] {
						seenLeaf[leaf] = true
						syncedLeaves = append(syncedLeaves, leaf)
					}
				}
			}
		}
	}
	visit(dir, name, host)
	allHost := idx.isAllHostGroup(dir, name, map[string]*bool{})
	return gnLeaves, syncedLeaves, allHost
}

func (idx *Index) isAllHostGroup(dir, name string, memo map[string]*bool) bool {
	key := dir + ":" + name
	if r, ok := memo[key]; ok {
		return r != nil && *r
	}
	memo[key] = nil
	r := idx.isAllHostGroupUncached(dir, name, memo)
	memo[key] = &r
	return r
}

func (idx *Index) isAllHostGroupUncached(dir, name string, memo map[string]*bool) bool {
	sentinel := idx.Sentinel[dir]
	if sentinel == nil {
		return false
	}
	t := sentinel.target(name, RegionBelow)
	if t == nil || t.Template != "group" || t.OpaqueDeps {
		return false
	}
	if t.Condition == "is_host" {
		return true
	}
	hasEdge := false
	for _, l := range sentinel.Literals {
		if l.Target != t || (l.Attr != "deps" && l.Attr != "public_deps") || l.InnerAttr != "" {
			continue
		}
		refs := idx.Resolver.Resolve(l)
		if len(refs) == 0 {
			return false
		}
		for _, r := range refs {
			if r.Side != RegionBelow {
				return false
			}
			rSentinel := idx.Sentinel[r.Dir]
			if rSentinel == nil {
				return false
			}
			hasEdge = true
			if isHostRef(r, rSentinel) {
				continue
			}
			if ct := rSentinel.target(r.Target, RegionBelow); ct != nil && ct.Template == "group" && r.RefName == r.Target && idx.isAllHostGroup(r.Dir, r.Target, memo) {
				continue
			}
			return false
		}
	}
	return hasEdge
}

// isLibrary reports whether `t` defines a library, as opposed to e.g. a
// helper binary, component, or package in a test directory.
func isLibrary(t *Target) bool {
	tmpl := strings.ToLower(t.Template)
	if strings.Contains(tmpl, "fuzzer") {
		return false
	}
	switch tmpl {
	case "rustc_macro", "rustc_staticlib", "rustc_cdylib", "rustc_dylib", "fuchsia_rust_dso", "fuchsia_cc_dso", "fidl":
		return true
	}
	return strings.Contains(tmpl, "librar") || strings.Contains(tmpl, "source_set")
}

// relatedDir reports whether `other` is an ancestor of `dir`, or, if
// `siblings`, a sibling of it or its Zircon `zircon/system/ulib/<name>` pair.
func relatedDir(dir, other string, siblings bool) bool {
	if other == "" {
		return dir != ""
	}
	if strings.HasPrefix(dir, other+"/") || (siblings && path.Dir(dir) == path.Dir(other)) {
		return true
	}
	if siblings {
		if rest, ok := strings.CutPrefix(dir, "zircon/system/utest/"); ok && other == "zircon/system/ulib/"+rest {
			return true
		}
	}
	return false
}

// builtByGN reports whether anything in GN other than the synced sections
// of `other` and of the directories in `unit` still references the synced
// targets of sentinel directory `other`.
func (idx *Index) builtByGN(other string, unit map[string]bool) bool {
	if unit[other] {
		// A unit member's synced targets leave GN with the unit.
		return false
	}
	otherGN := path.Join(other, "BUILD.gn")
	for _, r := range idx.Refs[other] {
		if !r.HitsSynced() {
			continue
		}
		if r.Lit.Region == RegionBelow && (r.Lit.File == otherGN || unit[path.Dir(r.Lit.File)]) {
			continue
		}
		return true
	}
	return false
}

// mode decides whether a READY directory's BUILD.gn can be deleted.
func (idx *Index) mode(dir string, sentinel *FileIndex, unit map[string]bool) Mode {
	gnFile := path.Join(dir, "BUILD.gn")
	if sentinel.AboveOther > 0 {
		return ModeStripBelowSentinel
	}
	for _, t := range sentinel.Targets {
		if t.Region == RegionAbove && !IsTestGroup(t) {
			return ModeStripBelowSentinel
		}
		if t.Region == RegionAbove && (t.InCondition || t.OpaqueDeps) {
			// Entries we can't see (from an `if` or a variable) might be other
			// tests that deleting BUILD.gn would drop from CQ.
			return ModeStripBelowSentinel
		}
	}
	// Every entry of the test groups above must be a synced test in this
	// directory; anything else (e.g. "integration:tests") would be lost.
	for _, l := range sentinel.Literals {
		if l.Region != RegionAbove || l.Target == nil || l.CallArgOf == "import" {
			continue
		}
		if l.Attr != "deps" && l.Attr != "public_deps" {
			continue
		}
		ok := false
		for _, r := range idx.Resolver.Resolve(l) {
			if r.Dir == dir && idx.isTestRef(r, sentinel) {
				ok = true
			}
		}
		if !ok {
			return ModeStripBelowSentinel
		}
	}
	// Anything other than a test group referencing a target above the
	// sentinel keeps BUILD.gn alive.
	for _, r := range idx.Refs[dir] {
		if r.Side != RegionAbove || r.Lit.File == gnFile || fromUnitBelow(r.Lit, unit) {
			continue
		}
		// References from another directory's below-sentinel section can't
		// be edited (bazel2gn owns it), so BUILD.gn must stay.
		if r.Lit.Region == RegionBelow || !IsTestGroup(r.Lit.Target) || (r.Lit.Attr != "deps" && r.Lit.Attr != "public_deps") {
			return ModeStripBelowSentinel
		}
	}
	return ModeDeleteBuildGN
}

// ScanAll computes reports for every sentinel directory, sorted by directory.
// Cycle units (see cycleUnits) whose every member is READY when their
// synced sections are removed together are reported READY, with Unit set.
func (idx *Index) ScanAll() []*DirReport {
	var reps []*DirReport
	pos := map[string]int{}
	for _, d := range idx.Resolver.SentinelDirs() {
		pos[d] = len(reps)
		reps = append(reps, idx.Scan(d))
	}
	for _, members := range cycleUnits(reps) {
		unit := map[string]bool{}
		for _, d := range members {
			unit[d] = true
		}
		var unitReps []*DirReport
		for _, d := range members {
			r := idx.scan(d, unit)
			if r.State != StateReady {
				unitReps = nil
				break
			}
			unitReps = append(unitReps, r)
		}
		for _, r := range unitReps {
			for _, d := range members {
				if d != r.Dir {
					r.Unit = append(r.Unit, d)
				}
			}
			reps[pos[r.Dir]] = r
		}
	}
	return reps
}

// cycleUnits returns the candidate cycle units among BLOCKED `reps`: strongly
// connected components (of at least two directories) of the graph where a
// directory points at the sentinel directories whose synced sections
// reference it, restricted to directories blocked only by synced sections,
// with no edge leaving the component. `unsync --waves` can't peel these: each
// member waits for another. Members and units are sorted.
func cycleUnits(reps []*DirReport) [][]string {
	edges := map[string][]string{}
	for _, r := range reps {
		if r.State != StateBlocked {
			continue
		}
		var out []string
		for _, b := range r.Blockers {
			if b.FromSentinelDir == "" {
				out = nil
				break
			}
			out = append(out, b.FromSentinelDir)
		}
		if len(out) > 0 {
			sort.Strings(out)
			edges[r.Dir] = slices.Compact(out)
		}
	}
	// Tarjan's algorithm.
	index := map[string]int{}
	low := map[string]int{}
	onStack := map[string]bool{}
	var stack []string
	var units [][]string
	var visit func(v string)
	visit = func(v string) {
		index[v] = len(index)
		low[v] = index[v]
		stack = append(stack, v)
		onStack[v] = true
		for _, w := range edges[v] {
			if _, ok := edges[w]; !ok {
				continue
			}
			if _, seen := index[w]; !seen {
				visit(w)
				low[v] = min(low[v], low[w])
			} else if onStack[w] {
				low[v] = min(low[v], index[w])
			}
		}
		if low[v] != index[v] {
			return
		}
		var comp []string
		for {
			w := stack[len(stack)-1]
			stack = stack[:len(stack)-1]
			onStack[w] = false
			comp = append(comp, w)
			if w == v {
				break
			}
		}
		if len(comp) < 2 {
			return
		}
		in := map[string]bool{}
		for _, d := range comp {
			in[d] = true
		}
		for _, d := range comp {
			for _, w := range edges[d] {
				if !in[w] {
					return
				}
			}
		}
		sort.Strings(comp)
		units = append(units, comp)
	}
	for d := range edges {
		if _, seen := index[d]; !seen {
			visit(d)
		}
	}
	sort.Slice(units, func(i, j int) bool { return units[i][0] < units[j][0] })
	return units
}

// Query returns every GN reference to synced targets matching `label`, which
// is "//dir", "//dir:*" or "//dir:target". References from the directory's
// own below-sentinel section, and Bazel labels (see IsBazelLabel), are
// omitted. Blockers whose source is dead GN code (directly or through dead
// synced directories) get DeadGN, DeadVia, and Confidence populated;
// test-group cleanup entries (see isTestGroupCleanup) are left unannotated.
func (idx *Index) Query(label string) ([]Reference, error) {
	if !strings.HasPrefix(label, "//") {
		return nil, fmt.Errorf("label %q must start with //", label)
	}
	dir, name, hasColon := strings.Cut(stripToolchain(label)[2:], ":")
	dir = strings.TrimSuffix(dir, "/")
	if !idx.Resolver.IsSentinelDir(dir) {
		return nil, fmt.Errorf("//%s has no BUILD.gn with the bazel2gn sentinel; gn2gone only indexes references to synced targets", dir)
	}
	all := !hasColon || name == "*"
	sentinel := idx.Sentinel[dir]
	if !all && sentinel.target(name, RegionBelow) == nil {
		return nil, fmt.Errorf("//%s:%s is not a synced (below-sentinel) target", dir, name)
	}
	gnFile := path.Join(dir, "BUILD.gn")
	var out []Reference
	var candidates []int
	for _, r := range idx.Refs[dir] {
		if r.Lit.File == gnFile && r.Lit.Region == RegionBelow {
			continue
		}
		if !r.HitsSynced() {
			continue
		}
		if all || r.Target == name || r.Tier == TierDir {
			if !idx.isTestGroupCleanup(r, sentinel) && sourceOf(r.Lit).kind != nodeRoot {
				candidates = append(candidates, len(out))
			}
			out = append(out, idx.toReference(r))
		}
	}
	if len(candidates) > 0 {
		lv := idx.computeLiveness(idx.ScanAll())
		for _, i := range candidates {
			out[i].DeadGN, out[i].DeadVia, out[i].Confidence = lv.deadChain(sourceOf(out[i].lit), dir)
		}
	}
	sortRefs(out)
	return out, nil
}

func sortRefs(refs []Reference) {
	sort.Slice(refs, func(i, j int) bool {
		a, b := refs[i], refs[j]
		if a.File != b.File {
			return a.File < b.File
		}
		if a.Line != b.Line {
			return a.Line < b.Line
		}
		if a.Column != b.Column {
			return a.Column < b.Column
		}
		if a.Target != b.Target {
			return a.Target < b.Target
		}
		return a.Tier < b.Tier
	})
}
