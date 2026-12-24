// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package gn2gone

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
	"go.fuchsia.dev/fuchsia/build/tools/bazel2gn"
)

// findGN locates gn: from $GN2GONE_TEST_GN (e.g. when running `go test`
// directly), or as test data staged next to the test binary by
// //build/tools/gn2gone:gn2gone_test_data.
func findGN(t *testing.T) string {
	t.Helper()
	if p := os.Getenv("GN2GONE_TEST_GN"); p != "" {
		return p
	}
	hostDir := map[string]string{"arm64": "host_arm64", "amd64": "host_x64"}[runtime.GOARCH]
	p, err := filepath.Abs(filepath.Join(hostDir, "test_data", "gn2gone", "gn"))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(p); err != nil {
		t.Fatalf("can't find gn test data (%v); set $GN2GONE_TEST_GN", err)
	}
	return p
}

func writeTree(t *testing.T, root string, files map[string]string) {
	t.Helper()
	for p, content := range files {
		full := filepath.Join(root, p)
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

const sentinel = bazel2gn.SentinelComment + "\n\nimport(\"//build/tools/bazel2gn/bazel_migration.gni\")\n\n"

func fixtureTree() map[string]string {
	return map[string]string{
		".gn": `buildconfig = "//build/BUILDCONFIG.gn"
default_args = {
  dir_pw = "//"
}
`,
		// READY, DELETE_BUILD_GN: only an assert and a test group above, and
		// the test is wired through //tools:host_tests.
		"lib/ready/BUILD.gn": `assert(is_host, "These targets are only compiled on host.")

group("tests") {
  testonly = true
  deps = [ ":ready_test($host_toolchain)" ]
}

` + sentinel + `go_library("ready") {
  sources = [ "ready.go" ]
}

go_test("ready_test") {
  library = ":ready"
}
`,
		"lib/ready/BUILD.bazel": `go_library(name = "ready")

go_test(name = "ready_test")
`,
		// No sentinel: parent test group.
		"lib/BUILD.gn": `group("tests") {
  testonly = true
  deps = [
    "other:tests",
    "ready:tests",
    "unwired:tests",
  ]
}
`,
		// BLOCKED through a template subtarget.
		"lib/blocked/BUILD.gn": sentinel + `rustc_library("blocked") {
  sources = [ "lib.rs" ]
}
`,
		"app/BUILD.gn": `# A comment mentioning "//lib/ready:ready" must not count.
executable("app") {
  deps = [ "//lib/blocked:blocked_rust" ]
}
`,
		// BLOCKED_TESTS_UNWIRED: no bazel_test_suite reaches the test.
		"lib/unwired/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":unwired_test" ]
}

` + sentinel + `go_library("unwired") {
}

go_test("unwired_test") {
}
`,
		"tools/BUILD.gn": `bazel_test_suite("bazel_tests") {
  target_tests = [
    "//lib/dual:d_tests",
    "//lib/opaque:o_test",
  ]
  host_tests = [
    "//lib/dt/tests:dt_test",
    "//lib/manualt:all",
    "//lib/tagged:all",
    "//lib/varsuite:suite",
    "//tools:host_tests",
  ]
}
`,
		"tools/BUILD.bazel": `test_suite(
    name = "host_tests",
    tests = ["//lib/ready:ready_test"],
)
`,
		// READY, STRIP_BELOW_SENTINEL: a live host tool shim above.
		"lib/strip/BUILD.gn": `bazel_host_tool("strip") {
  bazel_target = ":strip_bin"
}

` + sentinel + `go_binary("strip_bin") {
}
`,
		"bundles/BUILD.gn": `group("tools") {
  deps = [ "//lib/strip" ]
}
`,
		// EMPTY_SENTINEL.
		"lib/empty/BUILD.gn": `source_set("empty") {
}

` + sentinel,
		// BLOCKED through a variable from //.gn default_args.
		"lib/viavar/BUILD.gn": sentinel + `source_set("viavar") {
}
`,
		"third_party/pw/BUILD.gn": `group("x") {
  public_deps = [ "$dir_pw/lib/viavar" ]
}
`,
		// BLOCKED by a test group that bazel2gn generated (from a Bazel
		// test_suite) below another directory's sentinel. That entry can't be
		// edited, so //lib/suite must be unsynced first.
		"lib/suite/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [ "//lib/chained:chained_test" ]
}
`,
		"lib/chained/BUILD.gn": sentinel + `go_test("chained_test") {
}
`,
		// BLOCKED_TESTS_UNWIRED: a test_suite whose `tests` is a variable
		// doesn't count as "every test in the package".
		"lib/varsuite/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":vs_test" ]
}

` + sentinel + `go_test("vs_test") {
}
`,
		"lib/varsuite/BUILD.bazel": `TESTS = [":other_test"]

test_suite(
    name = "suite",
    tests = TESTS,
)

go_test(name = "vs_test")
`,
		// BLOCKED through a relative label in a .gni, used by the BUILD.gn
		// next to it (like //src/developer/ffx/lib/ffx_libraries_list.gni).
		"lib/ffx/libs.gni": `all_libs = [ "termio" ]
`,
		"lib/ffx/BUILD.gn": `import("libs.gni")
group("lib") {
  deps = []
  foreach(lib, all_libs) {
    deps += [ lib ]
  }
}
`,
		"lib/ffx/termio/BUILD.gn": sentinel + `rustc_library("termio") {
}
`,
		// BLOCKED_TESTS_UNWIRED: Bazel's implicit "every test in the
		// package" skips tests tagged "manual".
		"lib/manualt/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":m_test" ]
}

` + sentinel + `go_test("m_test") {
}
`,
		"lib/manualt/BUILD.bazel": `test_suite(name = "all")

go_test(
    name = "m_test",
    tags = ["manual"],
)
`,
		// BLOCKED_TESTS_UNWIRED: a test_suite with a `tags` filter selects a
		// subset, not every test.
		"lib/tagged/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":t_test" ]
}

` + sentinel + `go_test("t_test") {
}
`,
		"lib/tagged/BUILD.bazel": `test_suite(
    name = "all",
    tags = ["-flaky"],
)

go_test(name = "t_test")
`,
		// READY, but STRIP_BELOW_SENTINEL: the test group also pulls in tests
		// from a variable, which deleting BUILD.gn would drop from CQ.
		"lib/opaque/BUILD.gn": `import("//build/extra_tests.gni")

group("tests") {
  testonly = true
  deps = [ ":o_test" ] + extra_tests
}

` + sentinel + `go_test("o_test") {
}
`,
		// BLOCKED_DUAL_TESTED: //lib/dt/tests has no GN consumers, but GN
		// runs its test of //lib/dt, which GN still builds (//app2 uses it).
		"lib/dt/BUILD.gn": sentinel + `go_library("dt") {
}
`,
		"app2/BUILD.gn": `executable("app2") {
  deps = [ "//lib/dt" ]
}
`,
		"lib/dt/tests/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":dt_test" ]
}

` + sentinel + `go_test("dt_test") {
  deps = [ "//lib/dt" ]
}
`,
		// BLOCKED_TESTS_UNWIRED: the same test runs on host and on device in
		// GN, but Bazel only runs the device package (target_tests). The host
		// copy must not count as wired.
		"lib/dual/BUILD.gn": `group("tests") {
  testonly = true
  deps = [
    ":d_test($host_toolchain)",
    ":d_tests",
  ]
}

` + sentinel + `rustc_test("d_test") {
}

fuchsia_unittest_package("d_tests") {
  deps = [ ":d_test" ]
}
`,
		"lib/dual/BUILD.bazel": `rustc_test(name = "d_test")

fx_unittest_package(
    name = "d_tests",
    unit_tests = [":d_test"],
)

wrap_host_rust_test(
    name = "d_host_test",
    binary_name = "d_test",
)
`,
		// BLOCKED_DUAL_TESTED without a GN test group: the synced test of
		// //lib/media (still built by GN) isn't run by GN yet because its GN
		// package is still skipped, but its GN copy must stay.
		"lib/media/BUILD.gn": sentinel + `source_set("media") {
}
`,
		"app3/BUILD.gn": `executable("app3") {
  deps = [ "//lib/media" ]
}
`,
		"lib/media/unit_tests/BUILD.gn": sentinel + `executable("m_unit_test_bin") {
  testonly = true
  deps = [ "//lib/media" ]
}
`,
		// BLOCKED: a same-directory relative label (".:target").
		"lib/samedir/BUILD.gn": `group("samedir") {
  deps = [ ".:samedir_bin" ]
}

` + sentinel + `executable("samedir_bin") {
}
`,
		// Dynamic labels with no usable static prefix are reported.
		"build/dynamic.gni": `template("dyn") {
  group(target_name) {
    deps = [ "//$invoker.dir" ]
  }
}
`,
	}
}

func load(t *testing.T, root string) *Index {
	t.Helper()
	idx, stats, err := Load(context.Background(), LoadOptions{Root: root, GNBin: findGN(t), BatchSize: 3, Workers: 2})
	if err != nil {
		t.Fatalf("Load() error: %v", err)
	}
	if len(stats.ParseErrors) > 0 {
		t.Fatalf("Load() parse errors: %v", stats.ParseErrors)
	}
	return idx
}

func TestScan(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, fixtureTree())
	idx := load(t, root)

	type result struct {
		State     State
		Mode      Mode
		Unwired   []string
		UnderTest []string
		Blockers  []string
	}
	got := map[string]result{}
	for _, r := range idx.ScanAll() {
		res := result{State: r.State, Mode: r.Mode, Unwired: r.UnwiredTests, UnderTest: r.UnderTest}
		for _, b := range r.Blockers {
			res.Blockers = append(res.Blockers, b.String())
		}
		got[r.Dir] = res
	}
	want := map[string]result{
		"lib/ready":   {State: StateReady, Mode: ModeDeleteBuildGN},
		"lib/strip":   {State: StateReady, Mode: ModeStripBelowSentinel},
		"lib/empty":   {State: StateEmptySentinel},
		"lib/unwired": {State: StateBlockedTestsUnwired, Unwired: []string{"unwired_test"}},
		"lib/blocked": {State: StateBlocked, Blockers: []string{
			`app/BUILD.gn:3 executable("app") deps "//lib/blocked:blocked_rust" -> :blocked [subtarget]`,
		}},
		"lib/viavar": {State: StateBlocked, Blockers: []string{
			`third_party/pw/BUILD.gn:2 group("x") public_deps "$dir_pw/lib/viavar" -> :viavar [var_substituted]`,
		}},
		"lib/chained": {State: StateBlocked, Blockers: []string{
			`lib/suite/BUILD.gn:7 group("tests") deps "//lib/chained:chained_test" -> :chained_test (synced in //lib/suite)`,
		}},
		"lib/suite":            {State: StateReady, Mode: ModeDeleteBuildGN},
		"lib/varsuite":         {State: StateBlockedTestsUnwired, Unwired: []string{"vs_test"}},
		"lib/opaque":           {State: StateReady, Mode: ModeStripBelowSentinel},
		"lib/dt/tests":         {State: StateBlockedDualTested, UnderTest: []string{"//lib/dt:dt"}},
		"lib/dual":             {State: StateBlockedTestsUnwired, Unwired: []string{"d_test (host)"}},
		"lib/media/unit_tests": {State: StateBlockedDualTested, UnderTest: []string{"//lib/media:media"}},
		"lib/media": {State: StateBlocked, Blockers: []string{
			`app3/BUILD.gn:2 executable("app3") deps "//lib/media" -> :media`,
			`lib/media/unit_tests/BUILD.gn:7 executable("m_unit_test_bin") deps "//lib/media" -> :media (synced in //lib/media/unit_tests)`,
		}},
		"lib/samedir": {State: StateBlocked, Blockers: []string{
			`lib/samedir/BUILD.gn:2 group("samedir") deps ".:samedir_bin" -> :samedir_bin`,
		}},
		"lib/dt": {State: StateBlocked, Blockers: []string{
			`app2/BUILD.gn:2 executable("app2") deps "//lib/dt" -> :dt`,
			`lib/dt/tests/BUILD.gn:11 go_test("dt_test") deps "//lib/dt" -> :dt (synced in //lib/dt/tests)`,
		}},
		"lib/manualt": {State: StateBlockedTestsUnwired, Unwired: []string{"m_test"}},
		"lib/tagged":  {State: StateBlockedTestsUnwired, Unwired: []string{"t_test"}},
		"lib/ffx/termio": {State: StateBlocked, Blockers: []string{
			`lib/ffx/libs.gni:1 all_libs "termio" -> (any target)`,
		}},
	}
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("ScanAll() diff (-want +got):\n%s", diff)
	}

	var unattributed []string
	for _, l := range idx.Resolver.Unattributed() {
		unattributed = append(unattributed, l.File+" "+l.Value)
	}
	if diff := cmp.Diff([]string{"build/dynamic.gni //$invoker.dir"}, unattributed); diff != "" {
		t.Errorf("Unattributed() diff (-want +got):\n%s", diff)
	}
}

// Tests found by the patterns in `bazel_test_suite(tests = ...)` are wired in
// both modes, unless an exclude of the same suite matches them, or a recursive
// pattern skips them for being tagged "manual". Labels in those attributes are
// Bazel labels, so they don't block.
func TestPatternWiring(t *testing.T) {
	root := t.TempDir()
	testGroup := func(entries ...string) string {
		return "group(\"tests\") {\n  testonly = true\n  deps = [ \"" + strings.Join(entries, "\", \"") + "\" ]\n}\n\n" + sentinel
	}
	writeTree(t, root, map[string]string{
		"src/BUILD.gn": `bazel_test_suite("bazel_tests") {
  tests = [
    "//src/...",
    "//src/manual:m2_test",
    "//pb/...",
    "//pbx:lib2_test",
  ]
  exclude_tests = [
    "//src/excl/...",
    "//src/one:skip_test",
    "//pb/sub:s_test",
  ]
}
`,
		// On host, a pattern only runs host-only rules: a_test through
		// a_host_test, h_test, g_test and d_test directly, and lib_test from
		// `with_host_unit_tests`, but not b_test.
		"src/one/BUILD.gn": testGroup(":a_test", ":c_test", ":a_test($host_toolchain)", ":b_test($host_toolchain)", ":d_test($host_toolchain)", ":g_test($host_toolchain)", ":h_test($host_toolchain)", ":lib_test($host_toolchain)", ":skip_test") + `rustc_test("a_test") {
}

action("d_test") {
  testonly = true
}

action("g_test") {
  testonly = true
}

rustc_test("lib_test") {
}

rustc_test("b_test") {
}

rustc_test("c_test") {
}

go_test("h_test") {
}

go_test("skip_test") {
}
`,
		// On device, a pattern only runs fx_test()s, so the raw a_test
		// counts because a_pkg packages it, but c_test doesn't.
		"src/one/BUILD.bazel": `rustc_test(name = "a_test")

fx_unittest_package(
    name = "a_pkg",
    unit_tests = [":a_test"],
)

wrap_host_rust_test(
    name = "a_host_test",
    binary_name = "a_test",
)

rustc_test(name = "b_test")

rustc_test(name = "c_test")

host_go_test(name = "h_test")

driver_bind_bytecode_test(name = "d_test")

golden_test(name = "g_test")

rustc_library(
    name = "lib",
    with_host_unit_tests = True,
)

fx_test(name = "skip_test")
`,
		// host_go_test() doesn't forward "manual" to its host_test().
		"src/manual/BUILD.gn": testGroup(":m_test", ":m2_test", ":hm_test($host_toolchain)") + `go_test("m_test") {
}

go_test("hm_test") {
}

go_test("m2_test") {
}
`,
		"src/manual/BUILD.bazel": `fx_test(
    name = "m_test",
    tags = ["manual"],
)

fx_test(
    name = "m2_test",
    tags = ["manual"],
)

host_go_test(
    name = "hm_test",
    tags = ["manual"],
)

test_suite(name = "all")
`,
		"src/excl/x/BUILD.gn": testGroup(":x_test") + `go_test("x_test") {
}
`,
		"src/excl/x/BUILD.bazel": `fx_test(name = "x_test")

test_suite(name = "all")
`,
		"pb/a/BUILD.gn": testGroup(":p_test") + `go_test("p_test") {
}
`,
		"pb/a/BUILD.bazel": `fx_test(name = "p_test")
`,
		"pb/sub/BUILD.gn": testGroup(":s_test") + `go_test("s_test") {
}
`,
		"pb/sub/BUILD.bazel": `fx_test(name = "s_test")
`,
		// "//pb/..." doesn't match the sibling "//pbx".
		// A label include of a `with_host_unit_tests` test runs it on host.
		"pbx/BUILD.gn": testGroup(":q_test", ":lib2_test($host_toolchain)") + `go_test("q_test") {
}

rustc_test("lib2_test") {
}
`,
		"pbx/BUILD.bazel": `fx_test(name = "q_test")

rustc_library(
    name = "lib2",
    with_host_unit_tests = True,
)
`,
	})
	idx := load(t, root)
	type result struct {
		State   State
		Unwired []string
	}
	got := map[string]result{}
	for _, r := range idx.ScanAll() {
		got[r.Dir] = result{r.State, r.UnwiredTests}
	}
	want := map[string]result{
		"src/one":    {State: StateBlockedTestsUnwired, Unwired: []string{"b_test (host)", "c_test", "skip_test"}},
		"src/manual": {State: StateBlockedTestsUnwired, Unwired: []string{"m_test"}},
		"src/excl/x": {State: StateBlockedTestsUnwired, Unwired: []string{"x_test"}},
		"pb/a":       {State: StateReady},
		"pb/sub":     {State: StateBlockedTestsUnwired, Unwired: []string{"s_test"}},
		"pbx":        {State: StateBlockedTestsUnwired, Unwired: []string{"q_test"}},
	}
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("ScanAll() diff (-want +got):\n%s", diff)
	}

	// An implicit "every test in the package" test_suite counts as wired
	// only if nothing in its package is excluded.
	for _, tc := range []struct {
		pkg  string
		want bool
	}{
		{"src/manual", true},
		{"src/excl/x", false},
	} {
		if got := idx.Wiring.Wired(tc.pkg, "all", false); got != tc.want {
			t.Errorf("Wired(%q, \"all\") = %t, want %t", tc.pkg, got, tc.want)
		}
	}
}

func TestDynamicLabels(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"lib/ready/BUILD.gn": sentinel + `source_set("ready") {
}
`,
		"lib/other/BUILD.gn": sentinel + `source_set("other") {
}
`,
		"app/BUILD.gn": `group("app") {
  deps = [
    # The dynamic part continues the last path component.
    "//lib/rea$x",
    # Only the target name is dynamic.
    "//lib/other:$y",
  ]
  data_deps = [ "//lib/re" + z ]
}
`,
		// Relative labels with a dynamic part.
		"lib/BUILD.gn": `group("g") {
  deps = [
    "rea$x:tests",
    "oth" + y,
  ]
}

# A list of directories turned into "$t:bin" labels: the bare entry may
# name any target in the directory, not just the default one.
foreach(t, [ "viafor" ]) {
  print("$t:bin")
}
`,
		"lib/viafor/BUILD.gn": `group("viafor") {
}

` + sentinel + `executable("bin") {
}
`,
	})
	idx := load(t, root)
	got := map[string][]string{}
	for _, r := range idx.ScanAll() {
		for _, b := range r.Blockers {
			got[r.Dir] = append(got[r.Dir], b.String())
		}
	}
	want := map[string][]string{
		"lib/ready": {
			`app/BUILD.gn:4 group("app") deps "//lib/rea$x" -> (any target) [dynamic_prefix]`,
			`app/BUILD.gn:8 group("app") data_deps "//lib/re" -> (any target) [dynamic_prefix]`,
			`lib/BUILD.gn:3 group("g") deps "rea$x:tests" -> (any target) [dynamic_prefix]`,
		},
		"lib/other": {
			`app/BUILD.gn:6 group("app") deps "//lib/other:$y" -> (any target) [dynamic_prefix]`,
			`lib/BUILD.gn:4 group("g") deps "oth" -> (any target) [dynamic_prefix]`,
		},
		"lib/viafor": {
			`lib/BUILD.gn:10 "viafor" -> (any target)`,
		},
	}
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("blockers diff (-want +got):\n%s", diff)
	}
	var unattributed []string
	for _, l := range idx.Resolver.Unattributed() {
		unattributed = append(unattributed, l.Value)
	}
	if diff := cmp.Diff([]string(nil), unattributed); diff != "" {
		t.Errorf("Unattributed() diff (-want +got):\n%s", diff)
	}
}

// Like //sdk/lib/c/libc.gni's `".$suffix"`: a trailing "." is the directory
// itself, so the string must not match a sibling sharing the name as a prefix
// (//sdk/lib/component), only directories under it.
func TestTrailingDot(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"sdk/c/libc.gni": `subtarget = ".$suffix"
`,
		"sdk/c/sub/BUILD.gn": sentinel + `source_set("sub") {
}
`,
		"sdk/component/BUILD.gn": sentinel + `source_set("component") {
}
`,
	})
	idx := load(t, root)
	got := map[string]State{}
	for _, r := range idx.ScanAll() {
		got[r.Dir] = r.State
	}
	want := map[string]State{"sdk/c/sub": StateBlocked, "sdk/component": StateReady}
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("states diff (-want +got):\n%s", diff)
	}
}

func TestQuery(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, fixtureTree())
	idx := load(t, root)

	refs, err := idx.Query("//lib/ready:ready_test")
	if err != nil {
		t.Fatalf("Query() error: %v", err)
	}
	var got []string
	for _, r := range refs {
		got = append(got, r.String())
	}
	want := []string{`lib/ready/BUILD.gn:5 group("tests") deps ":ready_test($host_toolchain)" -> :ready_test`}
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("Query() diff (-want +got):\n%s", diff)
	}

	if _, err := idx.Query("//app"); err == nil {
		t.Errorf("Query(//app) succeeded, want error for a directory without the sentinel")
	}
	if _, err := idx.Query("//lib/ready:nope"); err == nil {
		t.Errorf("Query(//lib/ready:nope) succeeded, want error for an unknown target")
	}
}

func TestQueryDeadBlockers(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"tools/BUILD.gn": `bazel_test_suite("bazel_tests") {
  tests = [ "//..." ]
}
`,
		"app/BUILD.gn": `executable("app") {
  deps = [
    "//mixed:lib",
  ]
}
`,
		"dead/BUILD.gn": `source_set("dead_lib") {
  deps = [
    "//direct:lib",
    "//mixed:lib",
  ]
}

fuchsia_component("dead_comp") {
  deps = [ "//direct:lib" ]
}

bootfs_files_for_assembly("dead_bootfs") {
  deps = [ "//direct:lib" ]
}

group("dead_grp") {
  testonly = true
  deps = [
    "//direct:lib",
    "//via_top:top",
    "//not_cleanup:not_cleanup_test",
    ":chained_lib",
  ]
}

source_set("chained_lib") {
  deps = [ "//chained:lib" ]
}

# Testonly test group referencing a non-test synced target is a blocker, not cleanup.
group("tests") {
  testonly = true
  deps = [ "//grp_blocks_lib:lib" ]
}
`,
		"direct/BUILD.gn": sentinel + `source_set("lib") {
}
`,
		"chained/BUILD.gn": sentinel + `source_set("lib") {
}
`,
		// File scope kept alive only by a dead target in the same file.
		"deadfile/BUILD.gn": `_unused = [ "//fscope:lib" ]

source_set("only_dead") {
}
`,
		"fscope/BUILD.gn": sentinel + `source_set("lib") {
}
`,
		// Transitive blocker through a BLOCKED_BY_DEAD_GN synced directory.
		"via_top/BUILD.gn": sentinel + `source_set("top") {
  deps = [ "//via_bot:bot" ]
}
`,
		"via_bot/BUILD.gn": sentinel + `source_set("bot") {
}
`,
		// Mixed live blocker, dead blocker, and test-group cleanup entry.
		"mixed/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":mixed_test($host_toolchain)" ]
}

` + sentinel + `source_set("lib") {
}

if (is_host) {
  rustc_test("mixed_test") {
  }
}
`,
		"mixed/BUILD.bazel": `host_rustc_test(name = "mixed_test")
`,
		// Non-IsTestGroup testonly group referencing a synced test IS a blocker.
		"not_cleanup/BUILD.gn": sentinel + `rustc_test("not_cleanup_test") {
}
`,
		// IsTestGroup referencing a non-test synced library IS a blocker.
		"grp_blocks_lib/BUILD.gn": sentinel + `source_set("lib") {
}
`,
		// READY directory referencing a downstream synced target is cleared by
		// `unsync --waves`, not dead GN.
		"wave/top/BUILD.gn": sentinel + `source_set("top") {
  deps = [ "//wave/bot:bot" ]
}
`,
		"wave/bot/BUILD.gn": sentinel + `source_set("bot") {
}
`,
		// A targetless BUILD.gn file scope whose only reference targets an
		// EMPTY_SENTINEL directory must stay live (not falsely annotated dead).
		"empty/BUILD.gn": sentinel,
		"emptyref/BUILD.gn": `_list = [ "//empty" ]
`,
		// Non-BUILD.gn files like BUILDCONFIG.gn must stay live at file scope.
		"buildcfg/BUILD.gn": sentinel + `source_set("lib") {
}
`,
		"build/config/BUILDCONFIG.gn": `default_deps = [ "//buildcfg:lib" ]
`,
	})
	idx := load(t, root)

	queryStrings := func(label string) []string {
		t.Helper()
		refs, err := idx.Query(label)
		if err != nil {
			t.Fatalf("Query(%q) error: %v", label, err)
		}
		var out []string
		for _, r := range refs {
			out = append(out, r.String())
		}
		return out
	}

	for _, tc := range []struct {
		label string
		want  []string
	}{
		{
			label: "//direct",
			want: []string{
				`dead/BUILD.gn:3 source_set("dead_lib") deps "//direct:lib" -> :lib [dead GN, high: //dead:dead_lib (library, high)]`,
				`dead/BUILD.gn:9 fuchsia_component("dead_comp") deps "//direct:lib" -> :lib [dead GN, high: //dead:dead_comp (component, high)]`,
				`dead/BUILD.gn:13 bootfs_files_for_assembly("dead_bootfs") deps "//direct:lib" -> :lib [dead GN, high: //dead:dead_bootfs (bootfs glue, high)]`,
				`dead/BUILD.gn:19 group("dead_grp") deps "//direct:lib" -> :lib [dead GN, medium: //dead:dead_grp (testonly group, medium)]`,
			},
		},
		{
			label: "//chained",
			want: []string{
				`dead/BUILD.gn:27 source_set("chained_lib") deps "//chained:lib" -> :lib [dead GN, medium: //dead:chained_lib (library, high), //dead:dead_grp (testonly group, medium)]`,
			},
		},
		{
			label: "//fscope",
			want: []string{
				`deadfile/BUILD.gn:1 _unused "//fscope:lib" -> :lib [dead GN, high: //deadfile:only_dead (library, high), deadfile/BUILD.gn (file scope) (file scope, high)]`,
			},
		},
		{
			label: "//via_bot",
			want: []string{
				`via_top/BUILD.gn:6 source_set("top") deps "//via_bot:bot" -> :bot (synced in //via_top) [dead GN, medium: //dead:dead_grp (testonly group, medium); via //via_top]`,
			},
		},
		{
			label: "//not_cleanup",
			want: []string{
				`dead/BUILD.gn:21 group("dead_grp") deps "//not_cleanup:not_cleanup_test" -> :not_cleanup_test [dead GN, medium: //dead:dead_grp (testonly group, medium)]`,
			},
		},
		{
			label: "//grp_blocks_lib",
			want: []string{
				`dead/BUILD.gn:33 group("tests") deps "//grp_blocks_lib:lib" -> :lib [dead GN, medium: //dead:tests (testonly group, medium)]`,
			},
		},
		{
			label: "//wave/bot",
			want: []string{
				`wave/top/BUILD.gn:6 source_set("top") deps "//wave/bot:bot" -> :bot (synced in //wave/top)`,
			},
		},
		{
			label: "//empty",
			want: []string{
				`emptyref/BUILD.gn:1 _list "//empty" -> (any target)`,
			},
		},
		{
			label: "//buildcfg",
			want: []string{
				`build/config/BUILDCONFIG.gn:1 default_deps "//buildcfg:lib" -> :lib`,
			},
		},
	} {
		if diff := cmp.Diff(tc.want, queryStrings(tc.label)); diff != "" {
			t.Errorf("Query(%s) diff (-want +got):\n%s", tc.label, diff)
		}
	}

	// Only the dead blocker is annotated; live blocker and test-group cleanup stay unannotated.
	mixedRefs, err := idx.Query("//mixed")
	if err != nil {
		t.Fatalf("Query(//mixed) error: %v", err)
	}
	var gotMixed []string
	for _, r := range mixedRefs {
		gotMixed = append(gotMixed, r.String())
	}
	wantMixed := []string{
		`app/BUILD.gn:3 executable("app") deps "//mixed:lib" -> :lib`,
		`dead/BUILD.gn:4 source_set("dead_lib") deps "//mixed:lib" -> :lib [dead GN, high: //dead:dead_lib (library, high)]`,
		`mixed/BUILD.gn:3 group("tests") deps ":mixed_test($host_toolchain)" -> :mixed_test`,
	}
	if diff := cmp.Diff(wantMixed, gotMixed); diff != "" {
		t.Errorf("Query(//mixed) diff (-want +got):\n%s", diff)
	}

	// Verify JSON omits dead_gn/dead_via/confidence for live and cleanup refs.
	raw, err := json.Marshal(mixedRefs)
	if err != nil {
		t.Fatal(err)
	}
	var objs []map[string]any
	if err := json.Unmarshal(raw, &objs); err != nil {
		t.Fatal(err)
	}
	for _, i := range []int{0, 2} {
		for _, k := range []string{"dead_gn", "dead_via", "confidence"} {
			if _, ok := objs[i][k]; ok {
				t.Errorf("mixedRefs[%d] JSON unexpectedly contains %q: %v", i, k, objs[i])
			}
		}
	}
	if objs[1]["confidence"] != "high" || objs[1]["dead_gn"] == nil {
		t.Errorf("mixedRefs[1] JSON missing dead_gn/confidence: %v", objs[1])
	}
	if _, ok := objs[1]["dead_via"]; ok {
		t.Errorf("mixedRefs[1] JSON unexpectedly contains dead_via: %v", objs[1])
	}

	// PlanUnsync never acts on BLOCKED_BY_DEAD_GN directories.
	reps := idx.ScanAll()
	if got := idx.Follow(reps, true, false); got != nil {
		t.Errorf("Follow(apply=true, rank=false) returned %v, want nil", got)
	}
	var deadReps []*DirReport
	var buildcfgState State
	for _, r := range reps {
		if r.State == StateBlockedByDeadGN {
			deadReps = append(deadReps, r)
		}
		if r.Dir == "buildcfg" {
			buildcfgState = r.State
		}
	}
	if buildcfgState != StateBlocked {
		t.Errorf("scan+Follow state for //buildcfg = %q, want %q", buildcfgState, StateBlocked)
	}
	if len(deadReps) == 0 {
		t.Fatal("expected at least one BLOCKED_BY_DEAD_GN directory")
	}
	plan := idx.PlanUnsync(deadReps)
	if len(plan.Dirs) != 0 {
		t.Errorf("PlanUnsync(BLOCKED_BY_DEAD_GN).Dirs = %v, want empty", plan.Dirs)
	}
	if plan.Skipped["direct"] != string(StateBlockedByDeadGN) {
		t.Errorf("plan.Skipped[direct] = %q, want %q", plan.Skipped["direct"], StateBlockedByDeadGN)
	}
}

func TestUnsync(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, fixtureTree())
	idx := load(t, root)

	plan := idx.PlanUnsync(idx.ScanAll())
	if diff := cmp.Diff([]string{"lib/opaque", "lib/ready", "lib/strip", "lib/suite"}, plan.Dirs); diff != "" {
		t.Errorf("plan.Dirs diff (-want +got):\n%s", diff)
	}
	if err := plan.Apply(t.Context(), root, findGN(t)); err != nil {
		t.Fatalf("Apply() error: %v", err)
	}

	if _, err := os.Stat(filepath.Join(root, "lib/ready/BUILD.gn")); !os.IsNotExist(err) {
		t.Errorf("lib/ready/BUILD.gn still exists, want deleted (err=%v)", err)
	}
	read := func(p string) string {
		b, err := os.ReadFile(filepath.Join(root, p))
		if err != nil {
			t.Fatal(err)
		}
		return string(b)
	}
	if diff := cmp.Diff(`group("tests") {
  testonly = true
  deps = [
    "other:tests",
    "unwired:tests",
  ]
}
`, read("lib/BUILD.gn")); diff != "" {
		t.Errorf("lib/BUILD.gn diff (-want +got):\n%s", diff)
	}
	if diff := cmp.Diff(`bazel_host_tool("strip") {
  bazel_target = ":strip_bin"
}
`, read("lib/strip/BUILD.gn")); diff != "" {
		t.Errorf("lib/strip/BUILD.gn diff (-want +got):\n%s", diff)
	}

	// Unsyncing //lib/suite unblocks //lib/chained on the next run.
	// Unsynced directories are no longer sentinel directories, so they're
	// not planned again.
	idx = load(t, root)
	plan = idx.PlanUnsync(idx.ScanAll())
	if diff := cmp.Diff([]string{"lib/chained"}, plan.Dirs); diff != "" {
		t.Errorf("second PlanUnsync() dirs diff (-want +got):\n%s", diff)
	}
}

func TestRemoveEntry(t *testing.T) {
	for _, tc := range []struct {
		line, literal, want string
		drop, wantErr       bool
	}{
		{line: `    ":foo",`, literal: ":foo", drop: true},
		{line: `    ":foo"  # comment`, literal: ":foo", drop: true},
		{line: `  deps = [ ":foo($host_toolchain)" ]`, literal: ":foo($host_toolchain)", want: `  deps = [ ]`},
		{line: `  deps = [ ":foo", ":bar" ]`, literal: ":foo", wantErr: true},
	} {
		got, drop, err := removeEntry(tc.line, tc.literal)
		if (err != nil) != tc.wantErr {
			t.Errorf("removeEntry(%q, %q) error = %v, wantErr %v", tc.line, tc.literal, err, tc.wantErr)
			continue
		}
		if drop != tc.drop || strings.TrimSpace(got) != strings.TrimSpace(strings.ReplaceAll(tc.want, "[ ]", "[]")) {
			t.Errorf("removeEntry(%q, %q) = (%q, %v), want (%q, %v)", tc.line, tc.literal, got, drop, tc.want, tc.drop)
		}
	}
}

// A string appended to an existing value can't start a label, so it must not
// block anything (like //build/test.gni's `_output_file += "." + ext`, which
// used to block every sentinel directory under //build). An absolute label
// is kept even then.
func TestSuffixLiterals(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"build/test.gni": `template("t") {
  _output_file = target_name
  _output_file += "." + _output_extension
  _label = invoker.label
  _label += ".$suffix"
  _tests = invoker.dir + ":tests"
  _abs = ""
  _abs += "//build/tools/abs:abs"
}
`,
		"build/tools/merge/BUILD.gn": sentinel + `executable("merge") {
}
`,
		"build/tools/abs/BUILD.gn": sentinel + `executable("abs") {
}
`,
		// Entries of a list appended with += are separate values: they
		// still resolve.
		"build/tools/BUILD.gn": `group("tools") {
  deps = []
  deps += [ "rel:rel" ]
  deps += [ "//build/tools/abslist:abslist" ]
}
`,
		"build/tools/rel/BUILD.gn": sentinel + `executable("rel") {
}
`,
		"build/tools/abslist/BUILD.gn": sentinel + `executable("abslist") {
}
`,
	})
	idx := load(t, root)
	got := map[string]State{}
	for _, r := range idx.ScanAll() {
		got[r.Dir] = r.State
	}
	want := map[string]State{
		"build/tools/merge":   StateReady,
		"build/tools/abs":     StateBlocked,
		"build/tools/rel":     StateBlocked,
		"build/tools/abslist": StateBlocked,
	}
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("states diff (-want +got):\n%s", diff)
	}
}

// A directory with its own library is assumed to test that library, even if
// its tests also depend on a GN-built library in an ancestor directory.
func TestDualTestedOwnLibrary(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"lib/a/BUILD.gn": sentinel + `go_library("a") {
}
`,
		"app/BUILD.gn": `executable("app") {
  deps = [
    "//lib/a",
    "//lib/fidl",
    "//lib/fwd",
    "//zircon/system/ulib/insp",
  ]
}
`,
		// Has its own library: not BLOCKED_DUAL_TESTED.
		"lib/a/sub/BUILD.gn": sentinel + `go_library("sub") {
  deps = [ "//lib/a" ]
}

go_test("sub_test") {
  deps = [
    ":sub",
    "//lib/a",
  ]
}
`,
		// Only tests: they test //lib/a.
		"lib/a/tests/BUILD.gn": sentinel + `go_test("a_test") {
  deps = [ "//lib/a" ]
}
`,
		// A helper binary isn't a library: the tests still test //lib/a.
		"lib/a/withbin/BUILD.gn": sentinel + `go_binary("helper") {
}

go_test("withbin_test") {
  deps = [ "//lib/a" ]
}
`,
		// Tests of hand-written GN libraries (kept in both build systems,
		// so with no sentinel) stay in GN too: one in a parent directory
		// (including via a subtarget like :hw_cpp)...
		"lib/hw/BUILD.gn": `fidl("hw") {
}
`,
		"lib/hw/test/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":hw_test" ]
}

` + sentinel + `go_test("hw_test") {
  deps = [ "//lib/hw:hw_cpp" ]
}
`,
		// ...one above the sentinel in an ancestor sentinel directory...
		"lib/anc/BUILD.gn": `source_set("anc_hw") {
}

` + sentinel + `go_library("anc_unused") {
}
`,
		"lib/anc/test/BUILD.gn": sentinel + `go_test("anc_test") {
  deps = [ "//lib/anc:anc_hw" ]
}
`,
		// ...and one above the sentinel in the same directory.
		"lib/mock/BUILD.gn": `source_set("mock") {
}

` + sentinel + `go_test("mock_test") {
  deps = [ ":mock" ]
}
`,
		// A private helper library above the sentinel that nothing else uses
		// is scaffolding, not GN-built code under test.
		"lib/privabove/BUILD.gn": `source_set("scaffolding") {
  visibility = [ ":*" ]
}

` + sentinel + `go_test("priv_test") {
  deps = [ ":scaffolding" ]
}
`,
		// A private library is test scaffolding, not the directory's own
		// library: the tests still test //lib/a, including in a sibling
		// test directory (where private scaffolding must not clear testOnly).
		"lib/a/wrapper/BUILD.gn": sentinel + `go_library("wrapper") {
  deps = [ "//lib/a" ]
  visibility = [ ":*" ]
}

go_test("wrapper_test") {
  deps = [ ":wrapper" ]
}
`,
		"lib/a-tests/BUILD.gn": sentinel + `rustc_library("wrapper") {
  deps = [ "//lib/a" ]
  visibility = [ ":*" ]
}

rustc_test("wrapper_test") {
  deps = [ ":wrapper" ]
}
`,
		// Hand-written Rust proc-macro in a sibling directory referenced via
		// proc_macro_deps still blocks the sibling test directory.
		"lib/pm/BUILD.gn": `rustc_macro("pm") {
}
`,
		"lib/pm-tests/BUILD.gn": sentinel + `rustc_test("pm_test") {
  proc_macro_deps = [ "//lib/pm" ]
}
`,
		// rustc_staticlib counts as a library (own library -> READY), whereas
		// fuchsia_library_fuzzer without testonly does not.
		"lib/a/staticlib/BUILD.gn": sentinel + `rustc_staticlib("c_api") {
  deps = [ "//lib/a" ]
}

go_test("c_api_test") {
  deps = [ ":c_api" ]
}
`,
		"lib/a/fuzzer/BUILD.gn": sentinel + `fuchsia_library_fuzzer("a_fuzzer") {
  deps = [ "//lib/a" ]
}

go_test("fuzzer_smoke_test") {
  deps = [ "//lib/a" ]
}
`,
		// Above-sentinel forwarding group in an ancestor sentinel directory
		// (like //src/ui/input/lib/injector) used by GN (//app): its tests
		// stay BLOCKED_DUAL_TESTED.
		"lib/fwd/BUILD.gn": `group("fwd") {
  public_deps = [ ":lib" ]
}

` + sentinel + `source_set("lib") {
}
`,
		"lib/fwd/tests/BUILD.gn": sentinel + `go_test("fwd_test") {
  deps = [ "//lib/fwd" ]
}
`,
		// An above-sentinel forwarding group that nothing outside the test's
		// own synced section uses does not make the synced library GN-built.
		"lib/deadfwd/BUILD.gn": `group("deadfwd") {
  public_deps = [ ":lib" ]
}

` + sentinel + `source_set("lib") {
}
`,
		"lib/deadfwd/tests/BUILD.gn": sentinel + `go_test("deadfwd_test") {
  deps = [ "//lib/deadfwd" ]
}
`,
		// An above-sentinel forwarding group reaching a non-private
		// hand-written library above the sentinel is unconditionally GN-built.
		"lib/fwdhw/BUILD.gn": `group("fwdhw") {
  public_deps = [ ":hw_lib" ]
}

source_set("hw_lib") {
}

` + sentinel + `go_library("unused") {
}
`,
		"lib/fwdhw/tests/BUILD.gn": sentinel + `go_test("fwdhw_test") {
  deps = [ "//lib/fwdhw" ]
}
`,
		// Zircon utest/<name> pairs with ulib/<name> (like
		// //zircon/system/utest/inspector -> //zircon/system/ulib/inspector).
		"zircon/system/ulib/insp/BUILD.gn": sentinel + `source_set("insp") {
}
`,
		"zircon/system/utest/insp/BUILD.gn": sentinel + `go_test("insp_test") {
  deps = [ "//zircon/system/ulib/insp" ]
}
`,
		// File-scope dependency variable list below the sentinel (like
		// handle_test_deps in //src/lib/fidl/rust/handle_tests): bare
		// directory labels inside it resolve as target deps.
		"lib/fidl/BUILD.gn": sentinel + `rustc_library("fidl") {
}
`,
		"lib/handle_tests/BUILD.gn": sentinel + `handle_test_deps = [
  "//lib/fidl",
  "//lib/hw:hw_cpp",
]

rustc_test("fidl_rust_handle_tests_bin") {
  deps = handle_test_deps + [ "//third_party:extra" ]
}

rustc_library("fidl_handle_tests") {
  deps = handle_test_deps
}
`,
	})
	idx := load(t, root)
	got := map[string]State{}
	for _, r := range idx.ScanAll() {
		got[r.Dir] = r.State
	}
	want := map[string]State{
		"lib/a":                    StateBlocked,
		"lib/a-tests":              StateBlockedDualTested,
		"lib/a/fuzzer":             StateBlockedDualTested,
		"lib/a/staticlib":          StateReady,
		"lib/a/sub":                StateReady,
		"lib/a/tests":              StateBlockedDualTested,
		"lib/anc":                  StateReady,
		"lib/anc/test":             StateBlockedDualTested,
		"lib/deadfwd":              StateBlocked,
		"lib/deadfwd/tests":        StateReady,
		"lib/fidl":                 StateBlocked,
		"lib/fwd":                  StateBlocked,
		"lib/fwd/tests":            StateBlockedDualTested,
		"lib/fwdhw":                StateReady,
		"lib/fwdhw/tests":          StateBlockedDualTested,
		"lib/handle_tests":         StateBlockedDualTested,
		"lib/hw/test":              StateBlockedDualTested,
		"lib/mock":                 StateBlockedDualTested,
		"lib/pm-tests":             StateBlockedDualTested,
		"lib/privabove":            StateReady,
		"lib/a/withbin":            StateBlockedDualTested,
		"lib/a/wrapper":            StateBlockedDualTested,
		"zircon/system/ulib/insp":  StateBlocked,
		"zircon/system/utest/insp": StateBlockedDualTested,
	}
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("states diff (-want +got):\n%s", diff)
	}
	if diff := cmp.Diff([]string{"//lib/fidl:fidl", "//lib/hw:hw"}, idx.Scan("lib/handle_tests").UnderTest); diff != "" {
		t.Errorf("handle_tests UnderTest diff (-want +got):\n%s", diff)
	}
}

// Synced tests that reach GN-built code in a descendant directory through a
// test helper there (like //src/lib/cobalt's unit tests reaching
// //src/lib/cobalt/cpp:metric_event_builder through cpp:unittests) stay
// BLOCKED_DUAL_TESTED. Descendants are matched per target across descendant
// directories: GN building some other target in the descendant doesn't count,
// but GN building it through another synced target there or a dynamic label
// does, including when the test reaches it through a file-scope variable, a
// dynamic reference, or another descendant directory. A test subtarget such as
// `:foo_test`, testonly GN targets, references to test helpers, and
// `test_deps`/`visibility`/`assert_no_deps` don't count as GN builds.
func TestDualTestedDescendant(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"app/BUILD.gn": `_extra_tests = [ "//lib/h/kid:foo_test" ]
_test_helpers = [ "//lib/k/kid:helper" ]

executable("app") {
  deps = [
    "//lib/c/cpp:metric",
    "//lib/d/helpers:other",
    "//lib/e/kid:bin",
    "//lib/f/kid:$name",
    "//lib/g/kid:impl",
    "//lib/m/kid:impl",
    "//lib/n/b:impl",
    "//lib/o/kid:lib",
  ]
  test_deps = [ "//lib/j/kid" ]
  assert_no_deps = [ "//lib/j/kid" ]
  visibility = [ "//lib/j/kid:*" ]
}

group("tests") {
  testonly = true
  deps = [
    "//lib/i/kid:driver",
    "//lib/l/kid:kid_test",
  ]
}
`,
		// Bare-dir refs in test_deps / assert_no_deps don't mark targets built.
		"lib/j/BUILD.gn": sentinel + `cc_test_executable("j_test") {
  testonly = true
  deps = [ "//lib/j/kid:impl" ]
}
`,
		"lib/j/kid/BUILD.gn": sentinel + `source_set("impl") {
}
`,
		// A file-scope list referencing a test helper doesn't mark its non-test
		// deps GN-built.
		"lib/k/BUILD.gn": sentinel + `cc_test_executable("k_test") {
  testonly = true
  deps = [ "//lib/k/kid:helper" ]
}
`,
		"lib/k/kid/BUILD.gn": sentinel + `source_set("impl") {
}

source_set("helper") {
  testonly = true
  deps = [ ":impl" ]
}
`,
		// Dynamic descendant ref when GN only runs tests in the child: READY.
		"lib/l/BUILD.gn": sentinel + `cc_test_executable("l_test") {
  testonly = true
  deps = [ "//lib/l/kid:$name" ]
}
`,
		"lib/l/kid/BUILD.gn": sentinel + `source_set("impl") {
}

cc_test_executable("kid_test") {
  testonly = true
  deps = [ ":impl" ]
}
`,
		// Dynamic descendant ref when GN builds a non-test target in the child.
		"lib/m/BUILD.gn": sentinel + `cc_test_executable("m_test") {
  testonly = true
  deps = [ "//lib/m/kid:$name" ]
}
`,
		"lib/m/kid/BUILD.gn": sentinel + `source_set("impl") {
}
`,
		// Multi-hop: helper in one child reaches GN-built target in another.
		"lib/n/BUILD.gn": sentinel + `cc_test_executable("n_test") {
  testonly = true
  deps = [ "//lib/n/a:helper" ]
}
`,
		"lib/n/a/BUILD.gn": sentinel + `source_set("helper") {
  testonly = true
  deps = [ "//lib/n/b:impl" ]
}
`,
		"lib/n/b/BUILD.gn": sentinel + `source_set("impl") {
}
`,
		// GN builds the child's non-test library only from a testonly group.
		"lib/i/BUILD.gn": sentinel + `cc_test_executable("i_test") {
  testonly = true
  deps = [ "//lib/i/kid:driver" ]
}
`,
		"lib/i/kid/BUILD.gn": sentinel + `source_set("driver") {
}
`,
		// Building a child's non-test rustc_library doesn't build its test_deps.
		"lib/o/BUILD.gn": sentinel + `cc_test_executable("o_test") {
  testonly = true
  deps = [ "//lib/o/kid:helper_lib" ]
}
`,
		"lib/o/kid/BUILD.gn": sentinel + `source_set("helper_lib") {
}

rustc_library("lib") {
  with_unit_tests = true
  test_deps = [ ":helper_lib" ]
}
`,
		// GN builds :impl only through the child's synced :bin.
		"lib/e/BUILD.gn": sentinel + `cc_test_executable("e_test") {
  testonly = true
  deps = [ "//lib/e/kid:helper" ]
}
`,
		"lib/e/kid/BUILD.gn": sentinel + `source_set("impl") {
}

executable("bin") {
  deps = [ ":impl" ]
}

source_set("helper") {
  testonly = true
  deps = [ ":impl" ]
}
`,
		// A dynamic label may name any synced target in the child.
		"lib/f/BUILD.gn": sentinel + `cc_test_executable("f_test") {
  testonly = true
  deps = [ "//lib/f/kid:helper" ]
}
`,
		"lib/f/kid/BUILD.gn": sentinel + `source_set("impl") {
}

source_set("helper") {
  testonly = true
  deps = [ ":impl" ]
}
`,
		// The child's helper reaches :impl through a file-scope variable.
		"lib/g/BUILD.gn": sentinel + `cc_test_executable("g_test") {
  testonly = true
  deps = [ "//lib/g/kid:helper" ]
}
`,
		"lib/g/kid/BUILD.gn": sentinel + `_helper_deps = [ ":impl" ]

source_set("impl") {
}

source_set("helper") {
  testonly = true
  deps = _helper_deps
}
`,
		// GN runs only :foo_test, which doesn't build :foo.
		"lib/h/BUILD.gn": sentinel + `cc_test_executable("h_test") {
  testonly = true
  deps = [ "//lib/h/kid:foo" ]
}
`,
		"lib/h/kid/BUILD.gn": sentinel + `rustc_library("foo") {
  with_unit_tests = true
}
`,
		"lib/c/BUILD.gn": sentinel + `cc_test_executable("unittests") {
  testonly = true
  deps = [ "//lib/c/cpp:unittests" ]
}

fuchsia_unittest_package("c_tests") {
  deps = [ ":unittests" ]
}
`,
		"lib/c/cpp/BUILD.gn": sentinel + `source_set("metric") {
}

source_set("unittests") {
  testonly = true
  deps = [ ":metric" ]
}
`,
		"lib/d/BUILD.gn": sentinel + `cc_test_executable("d_test") {
  testonly = true
  deps = [ "//lib/d/helpers:helper" ]
}
`,
		"lib/d/helpers/BUILD.gn": sentinel + `source_set("impl") {
}

source_set("helper") {
  testonly = true
  deps = [ ":impl" ]
}

source_set("other") {
}
`,
	})
	idx := load(t, root)
	got := map[string]State{}
	for _, r := range idx.ScanAll() {
		got[r.Dir] = r.State
	}
	want := map[string]State{
		"lib/c":         StateBlockedDualTested,
		"lib/c/cpp":     StateBlocked,
		"lib/d":         StateReady,
		"lib/d/helpers": StateBlocked,
		"lib/e":         StateBlockedDualTested,
		"lib/e/kid":     StateBlocked,
		"lib/f":         StateBlockedDualTested,
		"lib/f/kid":     StateBlocked,
		"lib/g":         StateBlockedDualTested,
		"lib/g/kid":     StateBlocked,
		"lib/h":         StateReady,
		"lib/h/kid":     StateBlocked,
		"lib/i":         StateReady,
		"lib/i/kid":     StateBlocked,
		"lib/j":         StateReady,
		"lib/j/kid":     StateBlocked,
		"lib/k":         StateReady,
		"lib/k/kid":     StateBlocked,
		"lib/l":         StateReady,
		"lib/l/kid":     StateBlocked,
		"lib/m":         StateBlockedDualTested,
		"lib/m/kid":     StateBlocked,
		"lib/n":         StateBlockedDualTested,
		"lib/n/a":       StateBlocked,
		"lib/n/b":       StateBlocked,
		"lib/o":         StateReady,
		"lib/o/kid":     StateBlocked,
	}
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("states diff (-want +got):\n%s", diff)
	}
	if diff := cmp.Diff([]string{"//lib/c/cpp:metric"}, idx.Scan("lib/c").UnderTest); diff != "" {
		t.Errorf("lib/c UnderTest diff (-want +got):\n%s", diff)
	}
	if diff := cmp.Diff([]string{"//lib/m/kid:impl"}, idx.Scan("lib/m").UnderTest); diff != "" {
		t.Errorf("lib/m UnderTest diff (-want +got):\n%s", diff)
	}
	if diff := cmp.Diff([]string{"//lib/n/b:impl"}, idx.Scan("lib/n").UnderTest); diff != "" {
		t.Errorf("lib/n UnderTest diff (-want +got):\n%s", diff)
	}
}

// GN test group entries that name synced aggregates: a Bazel alias or
// test_suite counts as wired when the tests behind it are, but a synced group
// that also reaches hand-written GN tests can't be unsynced: GN would stop
// running them.
func TestTestGroupAggregates(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"BUILD.gn": `group("root_gn_tests") {
  testonly = true
}
`,
		"tests/BUILD.gn": `group("tests") {
  testonly = true
  deps = [
    "//lib/agg:tests",
    "//lib/al:host_tests",
    "//lib/chain:tests",
    "//lib/cycle:tests",
    "//lib/dynagg:tests",
    "//lib/hostagg:all_tests",
    "//lib/hostbad:all_tests",
    "//lib/opaqueagg:tests",
    "//lib/overagg:tests",
    "//lib/partial:tests",
    "//lib/relagg:tests",
    "//lib/rootagg:tests",
    "//lib/selal:tests",
    "//lib/selident:tests",
    "//lib/tagged:tests",
    "//lib/tc:tests",
  ]
}
`,
		"tools/BUILD.gn": `bazel_test_suite("bazel_tests") {
  target_tests = [
    "//lib/agg:tests",
    "//lib/al/inner:x_test",
    "//lib/dynagg:tests",
    "//lib/hostbad:host_tests",
    "//lib/opaqueagg:tests",
    "//lib/overagg:t1_test",
    "//lib/partial:p1_test",
    "//lib/chain:tests",
    "//lib/relagg:tests",
    "//lib/rootagg:tests",
    "//lib/tc:tests",
    "//lib/tagged:t1_test",
    "//lib/selal:all",
    "//lib/selident:x_test",
  ]
  host_tests = [
    "//lib/hostagg:h_test",
  ]
}
`,
		// READY: the alias points at a test_suite whose only test is wired.
		"lib/al/BUILD.gn": sentinel + `group("host_tests") {
  testonly = true
  public_deps = [ "//lib/al/inner:host_tests" ]
}
`,
		"lib/al/BUILD.bazel": `alias(
    name = "host_tests",
    testonly = True,
    actual = "//lib/al/inner:host_tests",
)
`,
		"lib/al/inner/BUILD.gn": sentinel + `group("host_tests") {
  testonly = true
  deps = [ ":x_test" ]
}

go_test("x_test") {
}
`,
		"lib/al/inner/BUILD.bazel": `test_suite(
    name = "host_tests",
    tests = [":x_test"],
)

go_test(name = "x_test")
`,
		// BLOCKED_TESTS_UNWIRED: only one of the test_suite's tests is wired.
		"lib/partial/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [
    ":p1_test",
    ":p2_test",
  ]
}

go_test("p1_test") {
}

go_test("p2_test") {
}
`,
		"lib/partial/BUILD.bazel": `test_suite(
    name = "tests",
    tests = [
        ":p1_test",
        ":p2_test",
    ],
)

go_test(name = "p1_test")

go_test(name = "p2_test")
`,
		// BLOCKED_TESTS_UNWIRED: wired in Bazel, but the synced group is how
		// GN reaches a hand-written GN test group.
		"lib/agg/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [ "//lib/agg/gnonly:tests" ]
}
`,
		"lib/agg/BUILD.bazel": `test_suite(
    name = "tests",
    tests = ["//lib/agg/gnonly:tests"],
)
`,
		"lib/agg/gnonly/BUILD.gn": `group("tests") {
  testonly = true
}
`,
		// BLOCKED_TESTS_UNWIRED: the GN-only test is behind a synced group in
		// another sentinel directory, which nothing else in GN reaches.
		"lib/chain/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [ "//lib/chain/inner:tests" ]
}
`,
		"lib/chain/BUILD.bazel": `test_suite(
    name = "tests",
    tests = ["//lib/chain/inner:tests"],
)
`,
		"lib/chain/inner/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [ "//lib/agg/gnonly:tests" ]
}
`,
		// BLOCKED_TESTS_UNWIRED: a toolchain suffix doesn't hide a GN-only
		// test.
		"lib/tc/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  public_deps = [ "//lib/agg/gnonly:tests($host_toolchain)" ]
}
`,
		"lib/tc/BUILD.bazel": `test_suite(
    name = "tests",
    tests = ["//lib/agg/gnonly:tests"],
)
`,
		// BLOCKED_TESTS_UNWIRED: aliases pointing at each other are never
		// wired.
		"lib/cycle/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [ ":c_test" ]
}

go_test("c_test") {
}
`,
		"lib/cycle/BUILD.bazel": `alias(
    name = "tests",
    actual = ":other",
)

alias(
    name = "other",
    actual = ":tests",
)

go_test(name = "c_test")
`,
		// BLOCKED_TESTS_UNWIRED: an alias that can't be expanded isn't a
		// test, so the package's implicit "every test" suite doesn't run it.
		"lib/selal/BUILD.gn": sentinel + `group("tests") {
  testonly = true
}
`,
		"lib/selal/BUILD.bazel": `test_suite(name = "all")

alias(
    name = "tests",
    actual = select({"//conditions:default": ":x"}),
)
`,
		// BLOCKED_TESTS_UNWIRED: a test_suite with a tags filter isn't
		// expanded, even if its listed tests are wired.
		"lib/tagged/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [ ":t1_test" ]
}

go_test("t1_test") {
}
`,
		"lib/tagged/BUILD.bazel": `test_suite(
    name = "tests",
    tags = ["-flaky"],
    tests = [":t1_test"],
)

go_test(name = "t1_test")
`,
		// BLOCKED_TESTS_UNWIRED: a bare relative label inside a synced group
		// (e.g. from path_overwrite) naming a non-sentinel GN-only directory
		// still counts as a GN-only leaf.
		"lib/relagg/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [ "gnonly" ]
}
`,
		"lib/relagg/BUILD.bazel": `test_suite(
    name = "tests",
    tests = ["//lib/relagg/gnonly"],
)
`,
		"lib/relagg/gnonly/BUILD.gn": `group("gnonly") {
  testonly = true
}
`,
		// BLOCKED_TESTS_UNWIRED: select() with an identifier key and 1 string
		// literal must not be treated as a plain string alias.
		"lib/selident/BUILD.gn": sentinel + `group("tests") {
  testonly = true
}

go_test("x_test") {
}
`,
		"lib/selident/BUILD.bazel": `alias(
    name = "tests",
    actual = select({HOST_CONSTRAINTS: ":x_test"}),
)

go_test(name = "x_test")
`,
		// BLOCKED_TESTS_UNWIRED: root "//:root_gn_tests" inside a synced group
		// is caught as a GN-only leaf.
		"lib/rootagg/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [ "//:root_gn_tests" ]
}
`,
		"lib/rootagg/BUILD.bazel": `test_suite(
    name = "tests",
    tests = ["//:root_gn_tests"],
)
`,
		// BLOCKED_TESTS_UNWIRED: OpaqueDeps and unresolved "$" dynamic deps
		// inside synced groups count as GN-only leaves.
		"lib/opaqueagg/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = extra_tests
}
`,
		"lib/opaqueagg/BUILD.bazel": `test_suite(name = "tests")
`,
		"lib/dynagg/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [ "$unmatched_var:tests" ]
}
`,
		"lib/dynagg/BUILD.bazel": `test_suite(name = "tests")
`,
		// READY: unconditional group("all_tests") transitioning internally to
		// host_tests($host_toolchain) is checked in modeHost.
		"lib/hostagg/BUILD.gn": sentinel + `if (is_host) {
  group("host_tests") {
    testonly = true
    public_deps = [ ":h_test" ]
  }
  go_test("h_test") {
  }
}

group("all_tests") {
  testonly = true
  public_deps = [ ":host_tests($host_toolchain)" ]
}
`,
		"lib/hostagg/BUILD.bazel": `alias(
    name = "host_tests",
    actual = ":h_test",
    target_compatible_with = HOST_CONSTRAINTS,
)

alias(
    name = "all_tests",
    actual = ":host_tests",
)

go_test(name = "h_test")
`,
		// BLOCKED_TESTS_UNWIRED: HOST_CONSTRAINTS target listed in
		// target_tests instead of host_tests does not count as wired.
		"lib/hostbad/BUILD.gn": sentinel + `if (is_host) {
  group("host_tests") {
    testonly = true
    public_deps = [ ":hb_test" ]
  }
  go_test("hb_test") {
  }
}

group("all_tests") {
  testonly = true
  public_deps = [ ":host_tests($host_toolchain)" ]
}
`,
		"lib/hostbad/BUILD.bazel": `alias(
    name = "host_tests",
    actual = ":hb_test",
    target_compatible_with = HOST_CONSTRAINTS,
)

alias(
    name = "all_tests",
    actual = ":host_tests",
)

go_test(name = "hb_test")
`,
		// BLOCKED_TESTS_UNWIRED: synced group adding an unwired synced test via
		// raw_overwrite in GN is caught by the RegionBelow leaf check.
		"lib/overagg/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [
    ":extra_test",
    ":t1_test",
  ]
}

go_test("t1_test") {
}

go_test("extra_test") {
}
`,
		"lib/overagg/BUILD.bazel": `test_suite(
    name = "tests",
    tests = [":t1_test"],
)

go_test(name = "t1_test")

go_test(name = "extra_test")
`,
	})
	idx := load(t, root)
	type result struct {
		State   State
		Unwired []string
	}
	got := map[string]result{}
	for _, r := range idx.ScanAll() {
		got[r.Dir] = result{r.State, r.UnwiredTests}
	}
	want := map[string]result{
		"lib/al":          {State: StateReady},
		"lib/al/inner":    {State: StateBlocked},
		"lib/dynagg":      {State: StateBlockedTestsUnwired, Unwired: []string{"$unmatched_var:tests (GN-only, via :tests)"}},
		"lib/hostagg":     {State: StateReady},
		"lib/hostbad":     {State: StateBlockedTestsUnwired, Unwired: []string{"all_tests (host)"}},
		"lib/opaqueagg":   {State: StateBlockedTestsUnwired, Unwired: []string{"//lib/opaqueagg:tests (GN-only, via :tests)"}},
		"lib/overagg":     {State: StateBlockedTestsUnwired, Unwired: []string{"extra_test"}},
		"lib/partial":     {State: StateBlockedTestsUnwired, Unwired: []string{"tests"}},
		"lib/agg":         {State: StateBlockedTestsUnwired, Unwired: []string{"//lib/agg/gnonly:tests (GN-only, via :tests)"}},
		"lib/chain":       {State: StateBlockedTestsUnwired, Unwired: []string{"//lib/agg/gnonly:tests (GN-only, via :tests)"}},
		"lib/chain/inner": {State: StateBlocked},
		"lib/cycle":       {State: StateBlockedTestsUnwired, Unwired: []string{"tests"}},
		"lib/relagg":      {State: StateBlockedTestsUnwired, Unwired: []string{"gnonly (GN-only, via :tests)"}},
		"lib/rootagg":     {State: StateBlockedTestsUnwired, Unwired: []string{"//:root_gn_tests (GN-only, via :tests)"}},
		"lib/selal":       {State: StateBlockedTestsUnwired, Unwired: []string{"tests"}},
		"lib/selident":    {State: StateBlockedTestsUnwired, Unwired: []string{"tests"}},
		"lib/tagged":      {State: StateBlockedTestsUnwired, Unwired: []string{"tests"}},
		"lib/tc":          {State: StateBlockedTestsUnwired, Unwired: []string{"//lib/agg/gnonly:tests($host_toolchain) (GN-only, via :tests)"}},
	}
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("ScanAll() diff (-want +got):\n%s", diff)
	}
}

func TestUnsyncFollowUps(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"tools/BUILD.gn": `bazel_test_suite("bazel_tests") {
  target_tests = [
    "//lib/dyn/sub:sub_test",
    "//lib/y:y_test",
  ]
}
`,
		// STRIP_BELOW_SENTINEL leaves a private config that only the
		// stripped target used.
		"lib/x/BUILD.gn": `config("inc") {
  visibility = [ ":*" ]
  include_dirs = [ "." ]
}

` + sentinel + `source_set("x") {
  configs += [ ":inc" ]
}
`,
		// DELETE_BUILD_GN empties the parent test group, leaves visibility
		// patterns (hand-written and generated), and cleans BUILD.bazel.
		"lib/y/BUILD.gn": sentinel + `go_test("y_test") {
}
`,
		"lib/y/BUILD.bazel": `# Copyright 2026 The Fuchsia Authors. All rights reserved.

# GN keeps its own group("tests") above the sentinel.
# @bazel2gn:skip
test_suite(
    name = "tests",
    tests = [":y_test"],
)

# Keep include path until header moves.
# @bazel2gn:skip
fx_cc_test_binary(
    name = "y_test",
    srcs = ["y.cc"],  # @bazel2gn:path_overwrite:y_gn.cc
    gn_output_name = "y_test_bin",
    public_configs = [
        ":cfg",
    ],
)

idk_cc_shared_library_zx(
    name = "y_idk",
    srcs = ["y.cc"],
    configs = [":cfg"],
    inputs = ["y.ifs"],
    ldflags = ["-Wl,-soname=liby.so"],
)

rustc_staticlib(
    name = "y_rs",
    srcs = ["lib.rs"],
    gn_quiet_clippy = True,
    output_name = "y_rs_gn",
)

rustc_library(
    name = "y_rlib",
    srcs = ["lib.rs"],
    output_name = "y_rlib_gn",
)

fx_cc_shared_library(
    name = "y_so",
    srcs = ["y.cc"],
    configs = [":cfg"],
    friend = [":y_test"],
    public_configs = [":pub_cfg"],
)

resource(
    name = "y_res",
    sources = ["y.dat"],
    deps = [":y_gen"],
)

compiled_action(
    name = "y_gen",
    tool = ":gen_tool",
    depfile = "y.d",
    tool_output_name = "gen_tool_bin",
)

devicetree(
    name = "y_dt",
    srcs = ["y.dts"],
    gn_release_output = True,
)

icu_renamed_binary(
    name = "y_icu_bin",
    binary = ":y_test",
    gn_source = "y_test_bin",
)

rustc_fuzzer(
    name = "y_fuzz",
    srcs = ["fuzz.rs"],
    gn_disable_rustdoc = True,
    output_name = "y_fuzz_bin",
)

vulkan_executable(
    name = "y_vk",
    srcs = ["vk.cc"],
    configs = ["//build/config:Wno-conversion"],
    gn_output_name = "y_vk_bin",
)
`,
		"lib/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ "y:y_test" ]
}

group("dyn") {
}
`,
		"lib/z/BUILD.gn": `group("z") {
  visibility = [ "//lib/y:*" ]
}
`,
		"third_party/gen/BUILD.gn": `# Copyright 2026 The Fuchsia Authors.
# DO NOT EDIT. THIS FILE IS GENERATED BY CARGO GNAW. EDIT THE CARGO TOML FILE

group("gen") {
  visibility = [ "//lib/y:*" ]
}
`,
		// Emptying a test group whose directory is listed as a bare entry in
		// another file's variable (like ffx's `_tools` -> `"$tool:tests"`)
		// warns about that caller.
		"ffx/tools/BUILD.gn": `_tools = [ "//lib/dyn" ]
group("tests") {
  testonly = true
  deps = []
  foreach(t, _tools) {
    deps += [ "$t:tests" ]
  }
}
`,
		"lib/dyn/defs.gni": `_here = rebase_path(".", root_build_dir)
`,
		"lib/dyn/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ "sub:sub_test" ]
}
`,
		"lib/dyn/sub/BUILD.gn": `config("sub_inc") {
  include_dirs = [
    "..",
    "//lib/dyn",
  ]
}

` + sentinel + `go_test("sub_test") {
}
`,
		"lib/dyn/sub/BUILD.bazel": `go_test(name = "sub_test")
`,
	})
	gnBin := findGN(t)
	idx := load(t, root)
	plan := idx.PlanUnsync(idx.ScanAll())
	if diff := cmp.Diff([]string{"lib/dyn/sub", "lib/x", "lib/y"}, plan.Dirs); diff != "" {
		t.Errorf("plan.Dirs diff (-want +got):\n%s", diff)
	}
	want := []string{
		`lib/BUILD.gn:1 group("tests") is now empty; remove it and the entries (including any dynamic ":tests" references) that point at it`,
		`lib/dyn/BUILD.gn:1 group("tests") is now empty; check dynamic ":tests" callers (ffx/tools/BUILD.gn:1) before removing it`,
		`lib/x/BUILD.gn:1 config("inc") was only used by the stripped targets; remove it if nothing else needs it`,
		`lib/y/BUILD.bazel:10 "# Keep include path until header moves." was above a removed bazel2gn item; check whether it still applies`,
		`lib/y/BUILD.bazel:3 "# GN keeps its own group(\"tests\") above the sentinel." mentions GN/bazel2gn; remove or update it`,
		`lib/z/BUILD.gn:2 "//lib/y:*" names a deleted BUILD.gn`,
		`third_party/gen/BUILD.gn:5 "//lib/y:*" names a deleted BUILD.gn (generated file: DO NOT EDIT. THIS FILE IS GENERATED BY CARGO GNAW. EDIT THE CARGO TOML FILE)`,
	}
	if diff := cmp.Diff(want, plan.FollowUps); diff != "" {
		t.Errorf("plan.FollowUps diff (-want +got):\n%s", diff)
	}
	if err := plan.Apply(context.Background(), root, gnBin); err != nil {
		t.Fatalf("Apply() error: %v", err)
	}
	gotBazel, err := os.ReadFile(filepath.Join(root, "lib/y/BUILD.bazel"))
	if err != nil {
		t.Fatal(err)
	}
	wantBazel := `# Copyright 2026 The Fuchsia Authors. All rights reserved.

# GN keeps its own group("tests") above the sentinel.
test_suite(
    name = "tests",
    tests = [":y_test"],
)

# Keep include path until header moves.
fx_cc_test_binary(
    name = "y_test",
    srcs = ["y.cc"],
)

idk_cc_shared_library_zx(
    name = "y_idk",
    srcs = ["y.cc"],
)

rustc_staticlib(
    name = "y_rs",
    srcs = ["lib.rs"],
)

rustc_library(
    name = "y_rlib",
    srcs = ["lib.rs"],
)

fx_cc_shared_library(
    name = "y_so",
    srcs = ["y.cc"],
)

resource(
    name = "y_res",
    sources = ["y.dat"],
)

compiled_action(
    name = "y_gen",
    tool = ":gen_tool",
)

devicetree(
    name = "y_dt",
    srcs = ["y.dts"],
)

icu_renamed_binary(
    name = "y_icu_bin",
    binary = ":y_test",
)

rustc_fuzzer(
    name = "y_fuzz",
    srcs = ["fuzz.rs"],
    output_name = "y_fuzz_bin",
)

vulkan_executable(
    name = "y_vk",
    srcs = ["vk.cc"],
    configs = ["//build/config:Wno-conversion"],
)
`
	if diff := cmp.Diff(wantBazel, string(gotBazel)); diff != "" {
		t.Errorf("lib/y/BUILD.bazel after Apply() diff (-want +got):\n%s", diff)
	}
}

func TestIsGNOnlyBazelAttr(t *testing.T) {
	// Validate schema invariants of the embedded shared JSON table.
	var raw map[string]gnOnlyBazelRuleSpec
	if err := json.Unmarshal(gnOnlyBazelAttrsJSON, &raw); err != nil {
		t.Fatalf("unmarshal gn_only_bazel_attrs.json: %v", err)
	}
	if len(raw) == 0 {
		t.Fatal("gn_only_bazel_attrs.json is empty")
	}
	for rule, spec := range raw {
		if len(spec.Loads) == 0 {
			t.Errorf("rule %q has empty loads list", rule)
		}
		if !slices.IsSorted(spec.Loads) {
			t.Errorf("rule %q loads are not sorted: %v", rule, spec.Loads)
		}
		for _, lbl := range spec.Loads {
			if !strings.HasPrefix(lbl, "//") || !strings.Contains(lbl, ":") {
				t.Errorf("rule %q has non-canonical load label %q", rule, lbl)
			}
		}
		if len(spec.Attrs) == 0 {
			t.Errorf("rule %q has empty attrs list", rule)
		}
		if !slices.IsSorted(spec.Attrs) {
			t.Errorf("rule %q attrs are not sorted: %v", rule, spec.Attrs)
		}
	}

	cases := []struct {
		kind, attr string
		want       bool
	}{
		// Positive cases covering newly synced rules and attributes.
		{"fx_cc_library", "friend", true},
		{"fx_cc_shared_library", "friend", true},
		{"cc_driver", "configs", true},
		{"cc_driver", "friend", true},
		{"deprecated_do_not_use_legacy_dfv1_cc_driver", "friend", true},
		{"cc_fuzzer", "disable_syslog_backend", true},
		{"cc_fuzzer", "public_configs", true},
		{"icu_executable", "disable_syslog_backend", true},
		{"devicetree", "gn_release_output", true},
		{"devicetree_visitor", "category", true},
		{"devicetree_visitor", "enable_sdk_source_set", true},
		{"devicetree_visitor", "friend", true},
		{"compiled_action", "depfile", true},
		{"compiled_action", "tool_output_name", true},
		{"fidl_golden_library", "non_fidl_deps", true},
		{"icu_renamed_binary", "gn_source", true},
		{"icu_resource", "deps", true},
		{"third_party_icu_headers", "icu_assembly", true},
		{"resource", "deps", true},
		{"resource_group", "deps", true},
		{"resource_tree", "deps", true},
		{"fuchsia_package_resource", "deps", true},
		{"fuchsia_package_resource_group", "deps", true},
		{"legacy_host_cc_test", "gn_output_name", true},
		{"vulkan_executable", "gn_output_name", true},
		{"vulkan_test", "disable_syslog_backend", true},
		{"dml_parser_cc_library", "public_configs", true},
		{"icu_source_set", "configs", true},
		{"fuchsia_cc_dso", "friend", true},
		{"dml_parser_rust_library", "output_name", true},
		{"icu_rustc_library", "output_name", true},
		{"rustc_embed_files", "output_name", true},
		{"vx_rust_library", "output_name", true},
		{"icu_rustc_staticlib", "gn_quiet_clippy", true},
		{"rustc_fuzzer", "gn_quiet_clippy", true},
		{"rustc_fuzzer", "gn_disable_rustdoc", true},
		{"idk_cc_source_library_zx", "build_as_static", true},
		{"idk_cc_static_library_zx", "ldflags", true},

		// Negative cases: attributes removed or actively used in Bazel.
		{"cc_fuzzer", "gn_output_name", false},
		{"cc_fuzzer", "output_name", false},
		{"icu_executable", "gn_output_name", false},
		{"icu_executable", "output_name", false},
		{"cc_driver", "public_configs", false},
		{"cc_driver", "output_name", false},
		{"rustc_fuzzer", "output_name", false},
		{"vulkan_executable", "configs", false},
		{"vulkan_test", "configs", false},
		{"rustc_binary", "output_name", false},
		{"fx_cc_binary", "deps", false},
	}
	for _, tc := range cases {
		if got := isGNOnlyBazelAttr(tc.kind, tc.attr); got != tc.want {
			t.Errorf("isGNOnlyBazelAttr(%q, %q) = %v, want %v", tc.kind, tc.attr, got, tc.want)
		}
	}
}

func TestUnsyncWaves(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, fixtureTree())
	gnBin := findGN(t)
	opts := LoadOptions{Root: root, GNBin: gnBin, BatchSize: 3, Workers: 2}
	idx, stats, err := Load(context.Background(), opts)
	if err != nil || len(stats.ParseErrors) > 0 {
		t.Fatalf("Load() = %v, %v", err, stats.ParseErrors)
	}
	plan, waves, err := UnsyncWaves(context.Background(), idx, opts)
	if err != nil {
		t.Fatalf("UnsyncWaves() error: %v", err)
	}
	if waves != 2 {
		t.Errorf("waves = %d, want 2", waves)
	}
	if diff := cmp.Diff([]string{"lib/chained", "lib/opaque", "lib/ready", "lib/strip", "lib/suite"}, plan.Dirs); diff != "" {
		t.Errorf("plan.Dirs diff (-want +got):\n%s", diff)
	}
	for _, f := range []string{"lib/ready/BUILD.gn", "lib/suite/BUILD.gn", "lib/chained/BUILD.gn"} {
		if _, err := os.Stat(filepath.Join(root, f)); !os.IsNotExist(err) {
			t.Errorf("%s still exists after UnsyncWaves (err=%v)", f, err)
		}
	}
}

func TestEmptyGroups(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		".gn": `buildconfig = "//build/BUILDCONFIG.gn"
default_args = {
  dir_pw = "//"
}
`,
		// Root BUILD.gn empty test group + local caller.
		"BUILD.gn": `group("root_tests") {
  testonly = true
  deps = []
}

group("all") {
  testonly = true
  deps = [ ":root_tests" ]
}
`,
		// Plain BUILD.gn empty group with bare-dir relative static caller and
		// non-dep bare-dir list caller, plus parent group("tests") that must
		// not false-match.
		"tools/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ "tests" ]
}

_dirs = [ "tests" ]
`,
		"tools/tests/BUILD.gn": `group("tests") {
  testonly = true
  deps = []
}
`,
		// Plain BUILD.gn empty group with omitted deps and dynamic callers
		// (bare-dir list + dynamic prefix), plus Bazel label and visibility
		// references that must not count.
		"lib/nodps/BUILD.gn": `group("tests") {
  testonly = true
}
`,
		"ffx/BUILD.gn": `_tools = [ "//lib/nodps" ]
foreach(t, [ "//lib/nodps:tests" ]) {
  print(t)
}
bazel_test_suite("b") {
  host_tests = [ "//lib/nodps:tests" ]
}
group("vis") {
  visibility = [ "//lib/nodps:tests" ]
  deps = [
    "//lib/nodps:$x",
    "//:root_tests",
    "$dir_pw/sdk/cpp:tests",
  ]
}
`,
		// Above-sentinel empty test group: discovered, and deps on the default
		// target "//sdk/cpp" must not match ":tests".
		"sdk/cpp/BUILD.gn": `group("tests") {
  testonly = true
  deps = []
}

` + sentinel + `source_set("cpp") {
}
`,
		"app/BUILD.gn": `executable("app") {
  deps = [ "//sdk/cpp" ]
}
`,
		// Below-sentinel static caller sets FromSentinelDir.
		"synced_caller/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = [ "//sdk/cpp:tests" ]
}
`,
		// Generated file header is captured.
		"gen/BUILD.gn": `# DO NOT EDIT. Generated by tool.
group("tests") {
  testonly = true
  deps = []
}
`,
		// Excluded cases:
		// 1. Below-sentinel empty test group.
		"excluded/below/BUILD.gn": sentinel + `group("tests") {
  testonly = true
  deps = []
}
`,
		// 2. Non-IsTestGroup (wrong name, missing testonly, extra attrs),
		//    conditional, internal if/foreach, top-level foreach/template,
		//    opaque deps.
		"excluded/misc/BUILD.gn": `group("placeholder") {
  deps = []
}

group("tests") {
  deps = []
}

group("licensed_tests") {
  testonly = true
  applicable_licenses = [ ":lic" ]
  deps = []
}

group("data_tests") {
  testonly = true
  data_deps = [ ":something" ]
  deps = []
}

if (target_cpu == "riscv64") {
  group("cond_tests") {
    testonly = true
  }
}

group("inner_if_tests") {
  testonly = true
  deps = []
  if (is_linux) {
  }
}

group("inner_foreach_tests") {
  testonly = true
  deps = []
  foreach(x, items) {
  }
}

group("opaque_tests") {
  testonly = true
  deps = some_var
}

foreach(x, items) {
  group("loop_tests") {
    testonly = true
    deps = []
  }
}

template("tmpl") {
  group("tmpl_tests") {
    testonly = true
    deps = []
  }
}
`,
	})

	idx := load(t, root)
	got := idx.EmptyGroups()

	type summary struct {
		Label           string
		File            string
		Dir             string
		Line            int
		Region          Region
		GeneratedHeader string
		Callers         []string
		DynamicCallers  []string
	}
	var gotSummaries []summary
	for _, g := range got {
		s := summary{
			Label:           g.Label,
			File:            g.File,
			Dir:             g.Dir,
			Line:            g.Line,
			Region:          g.Region,
			GeneratedHeader: g.GeneratedHeader,
			DynamicCallers:  g.DynamicCallers,
		}
		for _, c := range g.Callers {
			s.Callers = append(s.Callers, c.String())
		}
		gotSummaries = append(gotSummaries, s)
	}
	want := []summary{
		{
			Label:  "//:root_tests",
			File:   "BUILD.gn",
			Dir:    "",
			Line:   1,
			Region: RegionExternal,
			Callers: []string{
				`BUILD.gn:8 group("all") deps ":root_tests" -> :root_tests`,
				`ffx/BUILD.gn:12 group("vis") deps "//:root_tests" -> :root_tests`,
			},
		},
		{
			Label:           "//gen:tests",
			File:            "gen/BUILD.gn",
			Dir:             "gen",
			Line:            2,
			Region:          RegionExternal,
			GeneratedHeader: "DO NOT EDIT. Generated by tool.",
		},
		{
			Label:  "//lib/nodps:tests",
			File:   "lib/nodps/BUILD.gn",
			Dir:    "lib/nodps",
			Line:   1,
			Region: RegionExternal,
			Callers: []string{
				`ffx/BUILD.gn:2 "//lib/nodps:tests" -> :tests`,
			},
			DynamicCallers: []string{"ffx/BUILD.gn:1", "ffx/BUILD.gn:11"},
		},
		{
			Label:  "//sdk/cpp:tests",
			File:   "sdk/cpp/BUILD.gn",
			Dir:    "sdk/cpp",
			Line:   1,
			Region: RegionAbove,
			Callers: []string{
				`ffx/BUILD.gn:13 group("vis") deps "$dir_pw/sdk/cpp:tests" -> :tests [var_substituted]`,
				`synced_caller/BUILD.gn:7 group("tests") deps "//sdk/cpp:tests" -> :tests (synced in //synced_caller)`,
			},
		},
		{
			Label:  "//tools/tests:tests",
			File:   "tools/tests/BUILD.gn",
			Dir:    "tools/tests",
			Line:   1,
			Region: RegionExternal,
			Callers: []string{
				`tools/BUILD.gn:3 group("tests") deps "tests" -> :tests`,
			},
			DynamicCallers: []string{"tools/BUILD.gn:6"},
		},
	}
	if diff := cmp.Diff(want, gotSummaries); diff != "" {
		t.Errorf("EmptyGroups() diff (-want +got):\n%s", diff)
	}
}

func TestEmptyGroupsDynamicPrefixCap(t *testing.T) {
	root := t.TempDir()
	files := map[string]string{
		"sdk/lib/d00/BUILD.gn": `group("tests") {
  testonly = true
  deps = []
}
`,
		"caller/BUILD.gn": `group("c") {
  deps = [
    "//sdk/lib/$target_name:tests",
    "//sdk/lib/d0$n:tests",
  ]
}
`,
	}
	for i := 1; i <= maxDynamicDirs; i++ {
		files[fmt.Sprintf("sdk/lib/d%02d/BUILD.gn", i)] = `group("other") {}
`
	}
	writeTree(t, root, files)
	idx := load(t, root)
	got := idx.EmptyGroups()
	if len(got) != 1 {
		t.Fatalf("len(EmptyGroups()) = %d, want 1", len(got))
	}
	// "//sdk/lib/$target_name:tests" spans 51 BUILD.gn dirs (> maxDynamicDirs)
	// and must be dropped; "//sdk/lib/d0$n:tests" spans 10 (<= maxDynamicDirs)
	// and must be kept.
	if diff := cmp.Diff([]string{"caller/BUILD.gn:4"}, got[0].DynamicCallers); diff != "" {
		t.Errorf("DynamicCallers diff (-want +got):\n%s", diff)
	}
}

// scanStates returns the state of every sentinel directory.
func scanStates(idx *Index) map[string]State {
	got := map[string]State{}
	for _, r := range idx.ScanAll() {
		got[r.Dir] = r.State
	}
	return got
}

// Synced directories blocked only by each other's synced sections are READY
// as a unit, checked as a whole, and planned only together.
func TestCycleUnits(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		// A plain two-directory cycle.
		"a/BUILD.gn": sentinel + `source_set("a") {
  deps = [ "//b" ]
}
`,
		"b/BUILD.gn": sentinel + `source_set("b") {
  deps = [ "//a" ]
}
`,
		// A cycle with an outside reference stays BLOCKED.
		"c/BUILD.gn": sentinel + `source_set("c") {
  deps = [ "//d" ]
}
`,
		"d/BUILD.gn": sentinel + `source_set("d") {
  deps = [ "//c" ]
}
`,
		"app/BUILD.gn": `executable("app") {
  deps = [ "//c" ]
}
`,
		// A cycle whose member has an unwired test stays BLOCKED.
		"g/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":g_test" ]
}

` + sentinel + `source_set("g") {
  deps = [ "//h" ]
}

go_test("g_test") {
}
`,
		"h/BUILD.gn": sentinel + `source_set("h") {
  deps = [ "//g" ]
}
`,
		// A three-directory unit.
		"x/BUILD.gn": sentinel + `source_set("x") {
  deps = [
    "//x/sub:helper",
    "//y",
  ]
}
`,
		"x/sub/BUILD.gn": sentinel + `source_set("helper") {
  testonly = true
}

go_test("sub_test") {
  deps = [ "//x" ]
}
`,
		"y/BUILD.gn": sentinel + `source_set("y") {
  deps = [ "//x" ]
}
`,
		// p/testing's helper uses //p, whose tests run from a GN test group.
		// Both leave GN together, so //p isn't GN-built code under test.
		"p/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":p_test" ]
}

` + sentinel + `source_set("p") {
}

go_test("p_test") {
  deps = [ "//p/testing:helper" ]
}
`,
		"p/BUILD.bazel": `go_test(name = "p_test")
`,
		"p/testing/BUILD.gn": sentinel + `source_set("helper") {
  testonly = true
  deps = [ "//p" ]
}
`,
		"tools/BUILD.gn": `bazel_test_suite("bazel_tests") {
  tests = [ "//p:p_test" ]
}
`,
		// q/tests tests its sibling q/lib, which only q/tests and w (both in
		// the unit) use, so q/lib isn't GN-built code under test. q/lib
		// itself waits for the next wave.
		"q/tests/BUILD.gn": sentinel + `go_test("q_test") {
  deps = [
    "//q/lib",
    "//w",
  ]
}
`,
		"q/lib/BUILD.gn": sentinel + `source_set("lib") {
}
`,
		"w/BUILD.gn": sentinel + `source_set("w") {
  deps = [
    "//q/lib",
    "//q/tests:q_test",
  ]
}
`,
	})
	idx := load(t, root)
	want := map[string]State{
		"a": StateReady, "b": StateReady,
		"c": StateBlocked, "d": StateBlocked,
		"g": StateBlocked, "h": StateBlocked,
		"x": StateReady, "x/sub": StateReady, "y": StateReady,
		"p": StateReady, "p/testing": StateReady,
		"q/tests": StateReady, "w": StateReady, "q/lib": StateBlocked,
	}
	if diff := cmp.Diff(want, scanStates(idx)); diff != "" {
		t.Errorf("states diff (-want +got):\n%s", diff)
	}
	units := map[string][]string{}
	reps := idx.ScanAll()
	for _, r := range reps {
		if len(r.Unit) > 0 {
			units[r.Dir] = r.Unit
		}
	}
	wantUnits := map[string][]string{
		"a": {"b"}, "b": {"a"},
		"x": {"x/sub", "y"}, "x/sub": {"x", "y"}, "y": {"x", "x/sub"},
		"p": {"p/testing"}, "p/testing": {"p"},
		"q/tests": {"w"}, "w": {"q/tests"},
	}
	if diff := cmp.Diff(wantUnits, units); diff != "" {
		t.Errorf("units diff (-want +got):\n%s", diff)
	}
	// Without w in the unit, q/tests tests code that w's synced section
	// builds.
	if got := idx.scan("q/tests", map[string]bool{"q/tests": true}); got.State != StateBlocked {
		t.Errorf("scan(q/tests, {q/tests}).State = %s, want %s", got.State, StateBlocked)
	}
	if got := idx.gnBuiltUnderTest("q/tests", idx.Sentinel["q/tests"], nil, map[string]bool{"q/tests": true}); !slices.Equal(got, []string{"//q/lib:lib"}) {
		t.Errorf("gnBuiltUnderTest(q/tests, {q/tests}) = %v, want [//q/lib:lib]", got)
	}

	// Planning part of a unit skips it.
	var partial []*DirReport
	for _, r := range reps {
		if r.Dir == "a" || r.Dir == "x" || r.Dir == "y" {
			partial = append(partial, r)
		}
	}
	plan := idx.PlanUnsync(partial)
	if len(plan.Dirs) != 0 {
		t.Errorf("PlanUnsync(a, x, y).Dirs = %v, want none", plan.Dirs)
	}
	if got, want := plan.Skipped["a"], "READY only together with its cycle unit; also unsync //b"; got != want {
		t.Errorf("Skipped[a] = %q, want %q", got, want)
	}

	plan = idx.PlanUnsync(reps)
	if diff := cmp.Diff([]string{"a", "b", "p", "p/testing", "q/tests", "w", "x", "x/sub", "y"}, plan.Dirs); diff != "" {
		t.Errorf("plan.Dirs diff (-want +got):\n%s", diff)
	}
	if err := plan.Apply(t.Context(), root, findGN(t)); err != nil {
		t.Fatalf("Apply() error: %v", err)
	}
	want = map[string]State{"c": StateBlocked, "d": StateBlocked, "g": StateBlocked, "h": StateBlocked, "q/lib": StateReady}
	if diff := cmp.Diff(want, scanStates(load(t, root))); diff != "" {
		t.Errorf("states after Apply diff (-want +got):\n%s", diff)
	}
}

// The static text after the last dynamic part narrows the directories a
// dynamic label may name, like `build/testing/test_spec.gni`'s
// `"//vendor/" + x + "/build/testing/isolated:..."`.
func TestTrailingLiterals(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"vendor/a/lib/BUILD.gn": sentinel + `source_set("lib") {
}
`,
		"vendor/a/build/testing/isolated/BUILD.gn": sentinel + `group("allow") {
}
`,
		"vendor/b/thing/BUILD.gn": sentinel + `source_set("thing") {
}
`,
		"build/spec.gni": `template("spec") {
  group(target_name) {
    deps = [ "//vendor/" + split[1] + "/build/testing/isolated:allow" ]
    data_deps = [ "//vendor/${vendor}/build/testing/isolated:allow" ]
  }
}
`,
		// "/lib" may continue (e.g. "/lib/sub"), so it matches directories
		// containing it.
		"build/lib.gni": `libs = [ "//vendor/" + v + "/lib" ]
`,
		// Static operands of a chain all count towards the prefix, and a
		// trailing slash still matches the directory itself.
		"build/thing.gni": `things = [
  "//vendor/" + "b/th" + suffix,
  "//vendor/" + "b/thing/",
]
`,
		// Empty interpolation collapses "//", and a trailing "/" before ":"
		// names the slashless directory.
		"vendor/collapsed/BUILD.gn": sentinel + `source_set("collapsed") {
}
`,
		"build/collapse.gni": `a = "//vendor/${maybe}/collapsed:t"
b = "//vendor/" + x + "/collapsed/:t"
`,
		"vendor/dot/sub/BUILD.gn": sentinel + `source_set("sub") {
}
`,
		"vendor/dot/x.gni": `p = ".$suffix/sub:t"
`,
		// A "/" inside a dynamic target name after ":" must not act as a
		// directory tail.
		"tgt/a/BUILD.gn": sentinel + `source_set("a") {
}
`,
		"build/tgtslash.gni": `p = "//tgt/${x}:${y}/bar"
`,
	})
	idx := load(t, root)
	got := map[string][]string{}
	for _, r := range idx.ScanAll() {
		for _, b := range r.Blockers {
			got[r.Dir] = append(got[r.Dir], b.File+":"+fmt.Sprint(b.Line))
		}
	}
	want := map[string][]string{
		"vendor/a/build/testing/isolated": {"build/spec.gni:3", "build/spec.gni:4"},
		"vendor/a/lib":                    {"build/lib.gni:1"},
		"vendor/b/thing":                  {"build/thing.gni:2", "build/thing.gni:3"},
		"vendor/collapsed":                {"build/collapse.gni:1", "build/collapse.gni:2"},
		"vendor/dot/sub":                  {"vendor/dot/x.gni:1"},
		"tgt/a":                           {"build/tgtslash.gni:1"},
	}
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("blockers diff (-want +got):\n%s", diff)
	}

	for _, tc := range []struct {
		d, static, tail string
		want            bool
	}{
		{"vendor/a/build/x", "vendor/", "/build/x:t", true},
		{"vendor/a/build/xy", "vendor/", "/build/x:t", false},
		// Slash collapse (empty interpolation) and trailing "/" before ":".
		{"vendor/collapsed", "vendor/", "/collapsed:t", true},
		{"vendor/a/foo", "vendor/", "/foo/:bar", true},
		{"vendor/a", "vendor/", "/:bar", true},
		// The prefix and the tail can't overlap.
		{"vendor/x", "vendor/", "/vendor/x:t", false},
		{"vendor/a-tests", "vendor/", "-tests:t", true},
		{"vendor/a/lib/sub", "vendor/", "/lib", true},
		{"vendor/a/libx", "vendor/", "/lib/", false},
		// No constraint: only a target name, no "/" or ":", or "..".
		{"vendor/a", "vendor/", ":t", true},
		{"vendor/a", "vendor/", "_suffix", true},
		{"vendor/a", "vendor/", "/../b:t", true},
	} {
		if got := tailMatches(tc.d, tc.static, tc.tail); got != tc.want {
			t.Errorf("tailMatches(%q, %q, %q) = %v, want %v", tc.d, tc.static, tc.tail, got, tc.want)
		}
	}
}

// A relative dynamic string is expanded with each value a variable is
// assigned in the same file, like
// `third_party/crashpad/src/build/crashpad_buildconfig.gni`'s
// `"../../../$_mini_chromium_source_root"`, unless the file can't show every
// value.
func TestSameFileSubstitution(t *testing.T) {
	root := t.TempDir()
	files := map[string]string{
		"tp/crashpad/src/build/config.gni": `if (in_tree) {
  import("//tp/crashpad/root.gni")
  parent = crashpad_root + "/third_party/mc"
} else {
  parent = "../third_party/mc"
}
_root = "$parent/mc"
if (external) {
  import_root = "../../../$_root"
}
`,
		"q/a/x.gni": `declare_args() {
  v = "nothing"
}
w = "../$v"
`,
		"r/a/x.gni": `v = "nothing"
foreach(v, list) {
}
w = "../$v"
`,
		"s/a/x.gni": `v = "nothing"
v += "/more"
w = "../$v"
`,
		"t/a/x.gni": `v = "nothing"
w = "../$v"
w2 = "../" + v + ":x"
`,
		"u/a/x.gni": `v = "nothing"
template("tt") {
  w = "../$v"
}
`,
		// Toolchain suffix and trailing slash inside substituted values.
		"tc/a/x.gni": `v = "synced:lib($host_toolchain)"
w = "../$v"
s = "slash/"
w2 = "../$s"
`,
		// One-armed if (not definitely assigned): keep original value conservative.
		"onearm/a/x.gni": `if (cond) {
  v = "nothing"
}
w = "../$v"
`,
		// Read before unconditional assignment: must not substitute the later value.
		"before/a/x.gni": `w = "../$v"
v = "nothing"
`,
		// set_defaults() must not register file-scope variables.
		"sd/a/x.gni": `set_defaults("my_rule") {
  v = "nothing"
}
w = "../$v"
`,
		// Target-level forward_variables_from disables substitution.
		"fwd/a/BUILD.gn": `v = "nothing"
group("g") {
  forward_variables_from(other, "*")
  deps = [ "../$v" ]
}
`,
		// import() between assignment and use of a non-private var disables it.
		"imp/a/x.gni": `v = "nothing"
import("//imp/other.gni")
w = "../$v"
`,
		// Unbraced "$v" in concat and "$a" inside var must not merge with "_lib".
		"brace/a/x.gni": `v = "real"
v_lib = "nothing"
a = "real2"
a_lib = "nothing"
holder = "$a"
w1 = "../$v" + "_lib:lib"
w2 = "../${holder}_lib:lib"
`,
		// Capturing an imported variable before a later reassignment must
		// not substitute the later reassignment when expanding the copy.
		"copy/a/x.gni": `sub = "$x"
x = "nothing"
w = "../$sub"
`,
		// Target-level import() can shadow a file-scope variable.
		"timp/a/BUILD.gn": `v = "nothing"
group("g") {
  import("//timp/other.gni")
  deps = [ "../$v" ]
}
`,
		// Nested leading-"/" abort must abort the whole expansion rather
		// than narrowing a relative prefix past "..".
		"slash/a/b/x.gni": `v0 = "/../real"
v1 = "sub$v0"
w = "../../$v1"
`,
		// Hitting maxSubstDepth on a substitutable variable must abort the
		// whole expansion rather than narrowing past "..".
		"depth/a/b/x.gni": `v0 = "../real"
v1 = "$v0"
v2 = "$v1"
v3 = "$v2"
v4 = "sub/$v3"
w = "../../$v4"
`,
		// An unsubstitutable variable at maxSubstDepth stays dynamic
		// without aborting the outer expansion.
		"depthok/a/x.gni": `v1 = "$imported"
v2 = "$v1"
v3 = "$v2"
v4 = "sub/$v3"
w = "../$v4"
`,
	}
	for _, d := range []string{
		"tp/half", "tp/x/third_party/mc/mc", "third_party/mc/mc",
		"q/target", "r/target", "s/target",
		"t/target", "t/nothing",
		"u/target",
		"tc/synced", "tc/slash",
		"onearm/target", "before/target", "sd/target", "fwd/target", "imp/target",
		"brace/real_lib", "brace/real2_lib", "brace/nothing",
		"copy/target", "timp/target",
		"slash/real", "depth/real", "depthok/sub/hit", "depthok/other",
	} {
		files[d+"/BUILD.gn"] = sentinel + `source_set("lib") {
}
`
	}
	writeTree(t, root, files)
	want := map[string]State{
		"tp/half":                StateReady,
		"tp/x/third_party/mc/mc": StateBlocked,
		"third_party/mc/mc":      StateBlocked,
		"q/target":               StateBlocked,
		"r/target":               StateBlocked,
		"s/target":               StateBlocked,
		"t/target":               StateReady,
		"t/nothing":              StateBlocked,
		"u/target":               StateBlocked,
		"tc/synced":              StateBlocked,
		"tc/slash":               StateBlocked,
		"onearm/target":          StateBlocked,
		"before/target":          StateBlocked,
		"sd/target":              StateBlocked,
		"fwd/target":             StateBlocked,
		"imp/target":             StateBlocked,
		"brace/real_lib":         StateBlocked,
		"brace/real2_lib":        StateBlocked,
		"brace/nothing":          StateReady,
		"copy/target":            StateBlocked,
		"timp/target":            StateBlocked,
		"slash/real":             StateBlocked,
		"depth/real":             StateBlocked,
		"depthok/sub/hit":        StateBlocked,
		"depthok/other":          StateReady,
	}
	if diff := cmp.Diff(want, scanStates(load(t, root))); diff != "" {
		t.Errorf("states diff (-want +got):\n%s", diff)
	}
}

// Bare-directory entries in a single-assignment, file-scope literal-list
// variable in a BUILD.gn resolve to the union of target names produced by its
// actual uses (direct deps/public_deps/data_deps `+` expressions and
// static-suffix `foreach(item, var)` loops), falling back to TierDir on any
// opaque assignment, subtraction, target-local, .gni, or unhandled use.
func TestBareDirListVars(t *testing.T) {
	root := t.TempDir()
	files := map[string]string{
		// ffx/tools-style (without subtraction): public_deps = _tools plus
		// foreach appending :bin and :tests.
		"ffx/tools/BUILD.gn": `_tools = [
  "//ffx/plugins/ok",
  "//ffx/plugins/synced_bin",
  "//ffx/plugins/synced_both",
  "missing_bin",
]

group("tools") {
  public_deps = _tools
}

group("bins") {
  public_deps = []
  foreach(tool, _tools) {
    public_deps += [ "$tool:bin" ]
  }
}

group("tests") {
  testonly = true
  deps = []
  foreach(tool, _tools) {
    deps += [ "$tool:tests" ]
  }
}
`,
		"ffx/plugins/ok/BUILD.gn": `group("ok") {}
group("bin") {}
group("tests") {}
` + sentinel + `source_set("lib") {}
`,
		"ffx/plugins/synced_bin/BUILD.gn": `group("synced_bin") {}
group("tests") {}
` + sentinel + `executable("bin") {}
source_set("lib") {}
`,
		"ffx/plugins/synced_both/BUILD.gn": `group("synced_both") {}
` + sentinel + `group("tests") {
  testonly = true
}
executable("bin") {}
source_set("lib") {}
`,
		"ffx/tools/missing_bin/BUILD.gn": `group("missing_bin") {}
group("tests") {}
` + sentinel + `source_set("lib") {}
`,

		// Supported suffix forms, toolchain stripping, nested if/foreach inside
		// foreach body (bundles/infra/test-style at file scope), + list deps,
		// and not_needed.
		"forms/BUILD.gn": `_all = [ "a" ]
_base = [ "b" ]
_unused_nn = [ "c" ]
not_needed([ "_all", "_base", "_unused_nn" ])

group("g") {
  deps = _base + [ "//other:x" ]
  data_deps += _base
  public_deps = []
  foreach(t, _all) {
    if (is_host) {
      public_deps += [
        "${t}:tests",
        t + ":extra",
        "${t}:host($host_toolchain)",
        "${t}($host_toolchain)",
      ]
    } else {
      foreach(tc, [ host_toolchain ]) {
        public_deps += [
          t,
          "$t($tc)",
        ]
      }
    }
  }
}
`,
		"forms/a/BUILD.gn": `group("a") {}
group("tests") {}
group("extra") {}
group("host") {}
` + sentinel + `source_set("lib") {}
`,
		"forms/b/BUILD.gn": `group("b") {}
` + sentinel + `source_set("lib") {}
`,
		"forms/c/BUILD.gn": sentinel + `source_set("lib") {}
`,

		// A dir whose only above-sentinel target is group("tests") referenced via
		// a bare-dir list must stay STRIP_BELOW_SENTINEL (not DELETE_BUILD_GN).
		"strip/BUILD.gn": `_dirs = [ "pkg" ]
group("tests") {
  testonly = true
  deps = []
  foreach(d, _dirs) {
    deps += [ "$d:tests" ]
  }
}
`,
		"strip/pkg/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":t" ]
}
` + sentinel + `go_test("t") {}
`,
		"strip/pkg/BUILD.bazel": `go_test(name = "t")
`,
		"strip/wiring/BUILD.gn": `bazel_test_suite("all") {
  tests = [ "//strip/pkg:t" ]
}
`,

		// .gni files are out of scope: both underscore-prefixed and public lists
		// stay conservative TierDir.
		"gni/defs.gni": `_priv = [ "priv_stay" ]
pub = [ "pub_stay" ]
group("g") {
  deps = _priv + pub
}
`,
		"gni/priv_stay/BUILD.gn": `group("priv_stay") {}
` + sentinel + `source_set("lib") {}
`,
		"gni/pub_stay/BUILD.gn": `group("pub_stay") {}
` + sentinel + `source_set("lib") {}
`,

		// import() between assignment and use invalidates a non-_ variable, but
		// not a file-private _ variable.
		"imp/BUILD.gn": `pub_imp = [ "pub_stay" ]
_priv_imp = [ "priv_ok" ]
import("//imp/other.gni")
group("g") {
  deps = pub_imp + _priv_imp
}
`,
		"imp/pub_stay/BUILD.gn": `group("pub_stay") {}
` + sentinel + `source_set("lib") {}
`,
		"imp/priv_ok/BUILD.gn": `group("priv_ok") {}
` + sentinel + `source_set("lib") {}
`,

		// Conservative fallback cases: every directory below must stay BLOCKED
		// as TierDir, with placeholder names in invalidating statements so each case
		// tests fallback on the candidate assignment itself.
		"fb/BUILD.gn": `_plus_eq = [ "plus_eq" ]
_plus_eq += [ "other" ]
_minus_eq = [ "minus_eq" ]
_minus_eq -= [ "other" ]
_reassign = [ "reassign" ]
_reassign = [ "reassign2" ]
_cond_reassign = [ "cond_reassign" ]
if (is_host) {
  _cond_reassign = [ "other" ]
}
if (is_host) {
  _cond_only = [ "cond_only" ]
}
_non_lit = [ "non_lit" ] + [ "other" ]
_unused = [ "unused" ]
_fn_arg = [ "fn_arg" ]
print(_fn_arg)
_vis = [ "vis" ]
_indexed = [ "indexed" ]
_x = _indexed[0]
_interp = [ "interp" ]
_y = "${_interp}"
_interp_idx = [ "interp_idx" ]
_z = "${_interp_idx[0]}"
_acc_idx = [ "acc_idx" ]
_acc_idx[0] = "other"
_acc_mem = [ "acc_mem" ]
_acc_mem.x = "other"
_dep_sub = [ "dep_sub" ]
_dep_rhs = [ "dep_rhs" ]
_dep_meq = [ "dep_meq" ]
_for_sub = [ "for_sub" ]
_for_rhs = [ "for_rhs" ]
_for_plus_a = [ "for_plus_a" ]
_for_plus_b = [ "for_plus_b" ]
_dyn_suf = [ "dyn_suf" ]
_no_colon = [ "no_colon" ]
_sub_path = [ "sub_path" ]
_repeat_var = [ "repeat_var" ]
_bad_tc = [ "bad_tc" ]
_two_colon = [ "two_colon" ]
_empty_colon = [ "empty_colon" ]
_loop_print = [ "loop_print" ]
_loop_cond = [ "loop_cond" ]
_loop_shadow = [ "loop_shadow" ]
_meta = [ "meta" ]
_shadowed = [ "shadowed" ]
_loop_var = [ "loop_var" ]
foreach(_loop_var, [ "other" ]) {
}
_file_for = [ "file_for" ]
foreach(t, _file_for) {
  deps += [ "$t:bin" ]
}
group("g") {
  deps = _plus_eq + _minus_eq + _reassign + _cond_reassign + _non_lit + _fn_arg + _indexed + _interp + _interp_idx + _acc_idx + _acc_mem + _meta + _shadowed + _loop_var + _before
  if (is_host) {
    deps += _cond_only
  }
  deps += _dep_sub - _dep_rhs
  deps -= _dep_meq
  visibility = _vis
  metadata = {
    deps = _meta
  }
  _shadowed = [ "other" ]
  _grp_local = [ "grp_local" ]
  deps += _grp_local
  foreach(t, _for_sub - _for_rhs) {
    deps += [ "$t:bin" ]
  }
  foreach(t, _for_plus_a + _for_plus_b) {
    deps += [ "$t:bin" ]
  }
  foreach(t, _dyn_suf) {
    deps += [ "$t:$x" ]
  }
  foreach(t, _no_colon) {
    deps += [ "${t}_bin" ]
  }
  foreach(t, _sub_path) {
    deps += [ "$t/sub:bin" ]
  }
  foreach(t, _repeat_var) {
    deps += [ "${t}:prefix-${t}-test($host_toolchain)" ]
  }
  foreach(t, _bad_tc) {
    deps += [ "$t:bin($host_toolchain)extra" ]
  }
  foreach(t, _two_colon) {
    deps += [ "$t:a:b" ]
  }
  foreach(t, _empty_colon) {
    deps += [ "$t:" ]
  }
  foreach(t, _loop_print) {
    deps += [ "$t:bin" ]
    print(t)
  }
  foreach(t, _loop_cond) {
    if (t == "x") {
      deps += [ "$t:bin" ]
    }
  }
  foreach(t, _loop_shadow) {
    foreach(t, [ "other" ]) {
      deps += [ "$t:bin" ]
    }
  }
}
_before = [ "before" ]
`,
		// Reading back deps/public_deps/data_deps in the same target
		// invalidates candidates written to dep attributes there, while
		// defined(...) checks and reads in other targets stay exempted.
		"depread/BUILD.gn": `_direct = [ "direct" ]
_loop_def = [ "loop_def" ]
_loop_suf = [ "loop_suf" ]
_rhs = [ "rhs" ]
_pub = [ "pub" ]
_data = [ "data" ]
_cond_read = [ "cond_read" ]
_sub = [ "sub" ]
_idx = [ "idx" ]
_defined_ok = [ "defined_ok" ]
_other_ok = [ "other_ok" ]
_tpl_ok = [ "tpl_ok" ]
_noncand_body = [ "noncand_body" ]
group("g_direct") {
  deps = _direct
  public_deps = []
  foreach(d, deps) {
    public_deps += [ "$d:bin" ]
  }
}
group("g_loop_def") {
  deps = []
  foreach(d, _loop_def) {
    deps += [ d ]
  }
  public_deps = []
  foreach(x, deps) {
    public_deps += [ "$x:bin" ]
  }
}
group("g_loop_suf") {
  deps = []
  foreach(d, _loop_suf) {
    deps += [ "$d:bin" ]
  }
  other = deps
}
group("g_rhs") {
  deps = _rhs
  public_deps = []
  public_deps += deps
}
group("g_pub") {
  public_deps = _pub
  data_deps = []
  data_deps += public_deps
}
group("g_data") {
  data_deps = _data
  other = data_deps
}
group("g_cond_read") {
  deps = _cond_read
  if (defined(deps) && deps != []) {
  }
}
group("g_sub") {
  deps = _sub
  other = deps[0]
}
group("g_idx") {
  deps = _idx
  other = foo[deps]
}
group("g_defined_ok") {
  deps = _defined_ok
  assert(defined(deps))
  if (!defined(deps)) {
    deps = []
  }
  if (defined(public_deps) && defined(data_deps)) {
  }
  deps += [ "//other:x" ]
}
group("g_other_ok") {
  deps = _other_ok
}
template("g_tpl") {
  group(target_name) {
    deps = _tpl_ok
    if (defined(invoker.deps)) {
      deps += invoker.deps
    }
  }
}
group("g_unrelated_reader") {
  deps = [ "//other:x" ]
  public_deps = []
  foreach(d, deps) {
    public_deps += [ "$d:bin" ]
  }
}
group("g_noncand_body") {
  deps = _noncand_body
  foreach(x, unknown_list) {
    print(_noncand_body)
  }
}
`,
		// forward_variables_from disables narrowing at target scope and inside templates.
		"fwd/BUILD.gn": `_tools = [ "a" ]
group("g") {
  forward_variables_from(other, "*")
  deps = _tools
}
`,
		"fwd/a/BUILD.gn": `group("a") {}
` + sentinel + `source_set("lib") {}
`,
		"fwdtpl/BUILD.gn": `_tools = [ "a" ]
template("wrap") {
  forward_variables_from(invoker, "*")
}
group("g") {
  deps = _tools
}
`,
		"fwdtpl/a/BUILD.gn": `group("a") {}
` + sentinel + `source_set("lib") {}
`,
		// Deduplicating a test subtarget (foo_test) and a non-test subtarget
		// (foo_utils) of the same target must keep the non-test subtarget so
		// gnBuiltSynced and dual-test checks still see that GN builds :foo.
		"subtgt/BUILD.gn": `_dirs = [ "pkg" ]
group("g") {
  deps = []
  foreach(d, _dirs) {
    deps += [
      "$d:foo_test",
      "$d:foo_utils",
    ]
  }
}
`,
		"subtgt/pkg/BUILD.gn": sentinel + `rustc_library("foo") {}
`,
		"subtgt/pkg/tests/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":t" ]
}
` + sentinel + `go_test("t") {
  deps = [ "..:foo" ]
}
`,
		"subtgt/pkg/tests/BUILD.bazel": `go_test(name = "t")
`,
		"subtgt/wiring/BUILD.gn": `bazel_test_suite("all") {
  tests = [ "//subtgt/pkg/tests:t" ]
}
`,
		// Liveness: bare-dir list narrowing keeps only referenced above-sentinel
		// targets live, not an unrelated dead target in the same directory.
		"live/BUILD.gn": `_tools = [ "svc" ]
group("bins") {
  public_deps = []
  foreach(t, _tools) {
    public_deps += [ "$t:bin" ]
  }
}
`,
		"live/svc/BUILD.gn": `group("bin") {}
group("unused_tests") {
  testonly = true
  deps = [ ":lib" ]
}
` + sentinel + `source_set("lib") {}
`,
	}
	fbDirs := []string{
		"plus_eq", "minus_eq", "reassign", "reassign2", "cond_reassign", "cond_only",
		"non_lit", "unused", "fn_arg", "vis", "indexed", "interp", "interp_idx",
		"acc_idx", "acc_mem", "dep_sub", "dep_rhs", "dep_meq", "for_sub", "for_rhs",
		"for_plus_a", "for_plus_b", "dyn_suf", "no_colon", "sub_path", "repeat_var",
		"bad_tc", "two_colon", "empty_colon", "loop_print", "loop_cond",
		"loop_shadow", "meta", "shadowed", "loop_var", "file_for", "before",
		"grp_local",
	}
	for _, d := range fbDirs {
		files["fb/"+d+"/BUILD.gn"] = "group(\"" + d + "\") {}\ngroup(\"bin\") {}\n" + sentinel + "source_set(\"lib\") {}\n"
	}
	depReadFB := []string{"direct", "loop_def", "loop_suf", "rhs", "pub", "data", "cond_read", "sub", "idx", "noncand_body"}
	for _, d := range append(slices.Clone(depReadFB), "defined_ok", "other_ok", "tpl_ok") {
		if d == "direct" || d == "loop_def" {
			files["depread/"+d+"/BUILD.gn"] = "group(\"" + d + "\") {}\n" + sentinel + "executable(\"bin\") {}\n"
		} else {
			files["depread/"+d+"/BUILD.gn"] = "group(\"" + d + "\") {}\ngroup(\"bin\") {}\n" + sentinel + "source_set(\"lib\") {}\n"
		}
	}

	writeTree(t, root, files)
	idx := load(t, root)
	reps := idx.ScanAll()
	byDir := map[string]*DirReport{}
	for _, r := range reps {
		byDir[r.Dir] = r
	}

	wantState := map[string]State{
		"ffx/plugins/ok":          StateReady,
		"ffx/plugins/synced_bin":  StateBlocked,
		"ffx/plugins/synced_both": StateBlocked,
		"ffx/tools/missing_bin":   StateBlocked,
		"forms/a":                 StateReady,
		"forms/b":                 StateReady,
		"forms/c":                 StateBlocked,
		"strip/pkg":               StateReady,
		"gni/priv_stay":           StateBlocked,
		"gni/pub_stay":            StateBlocked,
		"imp/pub_stay":            StateBlocked,
		"imp/priv_ok":             StateReady,
		"fwd/a":                   StateBlocked,
		"fwdtpl/a":                StateBlocked,
		"depread/defined_ok":      StateReady,
		"depread/other_ok":        StateReady,
		"depread/tpl_ok":          StateReady,
		"subtgt/pkg":              StateBlocked,
		"subtgt/pkg/tests":        StateBlockedDualTested,
		"live/svc":                StateBlocked,
	}
	for _, d := range fbDirs {
		wantState["fb/"+d] = StateBlocked
	}
	for _, d := range depReadFB {
		wantState["depread/"+d] = StateBlocked
	}
	if diff := cmp.Diff(wantState, scanStates(idx)); diff != "" {
		t.Errorf("states diff (-want +got):\n%s", diff)
	}
	for _, d := range depReadFB {
		if bs := byDir["depread/"+d].Blockers; len(bs) != 1 || bs[0].Tier != TierDir || bs[0].Attr != "_"+d {
			t.Errorf("depread/%s blockers = %+v, want single TierDir blocker from _%s", d, bs, d)
		}
	}

	for _, d := range []string{"ffx/plugins/ok", "strip/pkg"} {
		if got := byDir[d].Mode; got != ModeStripBelowSentinel {
			t.Errorf("%s mode = %s, want %s", d, got, ModeStripBelowSentinel)
		}
	}
	var bothBlockers []string
	for _, b := range byDir["ffx/plugins/synced_both"].Blockers {
		bothBlockers = append(bothBlockers, b.String())
	}
	wantBoth := []string{
		`ffx/tools/BUILD.gn:4 _tools "//ffx/plugins/synced_both" -> :bin`,
		`ffx/tools/BUILD.gn:4 _tools "//ffx/plugins/synced_both" -> :tests`,
	}
	if diff := cmp.Diff(wantBoth, bothBlockers); diff != "" {
		t.Errorf("synced_both blockers diff (-want +got):\n%s", diff)
	}
	if got := byDir["ffx/plugins/synced_both"].Cleanup; len(got) != 0 {
		t.Errorf("synced_both cleanup = %v, want empty (list entries must not be auto-removed)", got)
	}
	if refs, err := idx.Query("//ffx/plugins/synced_bin:lib"); err != nil || len(refs) != 0 {
		t.Errorf("Query(synced_bin:lib) = %v, %v; want empty", refs, err)
	}
	if refs, err := idx.Query("//ffx/plugins/synced_bin:bin"); err != nil || len(refs) != 1 || refs[0].Target != "bin" {
		t.Errorf("Query(synced_bin:bin) = %v, %v; want 1 exact :bin ref", refs, err)
	}
	if bs := byDir["ffx/tools/missing_bin"].Blockers; len(bs) != 1 || bs[0].Tier != TierDir {
		t.Errorf("missing_bin blockers = %v, want single TierDir fallback", bs)
	}
	var subtgtRefs []Ref
	for _, r := range idx.Refs["subtgt/pkg"] {
		if r.Lit.File == "subtgt/BUILD.gn" && r.Lit.Attr == "_dirs" {
			subtgtRefs = append(subtgtRefs, r)
		}
	}
	if len(subtgtRefs) != 1 || subtgtRefs[0].Target != "foo" || subtgtRefs[0].Tier != TierPrefix || subtgtRefs[0].RefName != "foo_utils" {
		t.Errorf("subtgt/pkg _dirs refs = %+v, want single TierPrefix ref foo_utils on :foo", subtgtRefs)
	}
	if !idx.gnBuiltSynced("subtgt/pkg", nil, idx.Sentinel["subtgt/pkg"])["foo"] {
		t.Errorf("gnBuiltSynced(subtgt/pkg) missing foo; foo_test likely dropped foo_utils")
	}

	idx.Follow(reps, true)
	if got := byDir["live/svc"].State; got != StateBlockedByDeadGN {
		t.Errorf("live/svc state after Follow = %s, want %s", got, StateBlockedByDeadGN)
	}
}

func TestIsTestGroupNames(t *testing.T) {
	for name, want := range map[string]bool{
		"tests":          true,
		"unit_tests":     true,
		"hermetic-tests": true,
		"ctf-tests":      false,
		"bootfs-tests":   false,
		"kernel-tests":   false,
		"phys-tests":     false,
		"testsuite":      false,
		"all":            false,
	} {
		tg := &Target{Template: "group", Name: name, TestOnly: true, Attrs: []string{"testonly", "deps"}}
		if got := IsTestGroup(tg); got != want {
			t.Errorf("IsTestGroup(group(%q)) = %v, want %v", name, got, want)
		}
	}

	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"lib/x/BUILD.gn": sentinel + `go_test("x_test") {
}
`,
		"lib/x/BUILD.bazel": `go_test(name = "x_test")
`,
		"lib/BUILD.gn": `group("hermetic-tests") {
  testonly = true
  deps = [ "x:x_test" ]
}
`,
		"tools/BUILD.gn": `bazel_test_suite("bazel_tests") {
  tests = [ "//lib/x:x_test" ]
}
`,
	})
	if got := scanStates(load(t, root))["lib/x"]; got != StateReady {
		t.Errorf("lib/x state = %s, want %s", got, StateReady)
	}
}

// EditLines describes the plan without applying it.
func TestPlanEditLines(t *testing.T) {
	root := t.TempDir()
	tree := fixtureTree()
	tree["lib/strip/BUILD.bazel"] = "# @bazel2gn:skip\ngo_binary(name = \"strip_bin\")\n"
	writeTree(t, root, tree)
	idx := load(t, root)
	plan := idx.PlanUnsync(idx.ScanAll())
	want := []string{
		"delete lib/ready/BUILD.gn",
		"delete lib/suite/BUILD.gn",
		"truncate lib/opaque/BUILD.gn at line 8 (the sentinel and everything below it)",
		"truncate lib/strip/BUILD.gn at line 5 (the sentinel and everything below it)",
		`remove lib/BUILD.gn:5 "ready:tests"`,
		`remove lib/opaque/BUILD.gn:5 ":o_test"`,
		"strip lib/strip/BUILD.bazel: 1 lines, 0 trailing comments",
	}
	got := plan.EditLines()
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("EditLines() diff (-want +got):\n%s", diff)
	}
	if _, err := os.Stat(filepath.Join(root, "lib/ready/BUILD.gn")); err != nil {
		t.Errorf("lib/ready/BUILD.gn changed by planning: %v", err)
	}
}

// `scan --follow` follows blockers to hand-written code that nothing live
// uses, reports glue already in BUILD.bazel, and ranks root blockers.
func TestFollow(t *testing.T) {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		// Dead bootfs glue blocks its own directory.
		"bringup/dlog/BUILD.gn": `bootfs_files_for_assembly("bootfs") {
  deps = [ ":dlog" ]
}

` + sentinel + `executable("dlog") {
}
`,
		// An unreferenced testonly group blocks ex/lib, and through it
		// ex/lib/sub.
		"bundles/BUILD.gn": `group("ex") {
  testonly = true
  deps = [ "//ex/lib" ]
}
`,
		"ex/lib/BUILD.gn": sentinel + `source_set("lib") {
  deps = [ "//ex/lib/sub" ]
}
`,
		"ex/lib/sub/BUILD.gn": sentinel + `source_set("sub") {
}
`,
		// An unreferenced library.
		"dead/BUILD.gn": `rustc_library("l") {
  deps = [ "//d/x" ]
}
`,
		"d/x/BUILD.gn": sentinel + `source_set("x") {
}
`,
		// A package keeps its library, and so live/x and live/y, live.
		"app/BUILD.gn": `fuchsia_package("pkg") {
  deps = [ ":lib" ]
}

rustc_library("lib") {
  deps = [ "//live/x" ]
}
`,
		"live/x/BUILD.gn": sentinel + `source_set("x") {
  deps = [ "//live/y" ]
}
`,
		"live/y/BUILD.gn": sentinel + `source_set("y") {
}
`,
		// A file scope without targets, and a .gni list, are always live.
		"fs/BUILD.gn": `_list = [ "//f/x" ]
`,
		"f/x/BUILD.gn": sentinel + `source_set("x") {
}
`,
		"build/x.gni": `foo = [ "//g/x" ]
`,
		"g/x/BUILD.gn": sentinel + `source_set("x") {
}
`,
		// A dead library referenced by an unreferenced testonly group must
		// surface both dead targets and drop confidence to medium.
		"deadchain/BUILD.gn": `group("grp") {
  testonly = true
  deps = [ ":helper" ]
}

rustc_library("helper") {
  deps = [ "//dc/x" ]
}
`,
		"dc/x/BUILD.gn": sentinel + `source_set("x") {
}
`,
		// A file with an unnamed target alongside a dead-eligible named
		// target must keep its file-scope list live.
		"unnamed/BUILD.gn": `_list = [ "//un/x" ]
rustc_library("dead_side") {
}
foreach(n, [ "a" ]) {
  group(n) {
    deps = _list
  }
}
`,
		"un/x/BUILD.gn": sentinel + `source_set("x") {
}
`,
		// Dead glue whose name also exists in BUILD.bazel is dead, not
		// live glue to repoint.
		"deadglue/BUILD.gn": `bootfs_files_for_assembly("bootfs") {
  deps = [ ":bin" ]
}

` + sentinel + `executable("bin") {
}
`,
		"deadglue/BUILD.bazel": `cc_binary(name = "bootfs")
cc_binary(name = "bin")
`,
		// Above-sentinel dead-eligible library sharing a name with a
		// below-sentinel target: consumers must keep it (and its dep) live.
		"shadow/BUILD.gn": `if (is_host) {
  rustc_library("dup") {
    deps = [ "//shadow_dep" ]
  }
}

` + sentinel + `if (!is_host) {
  source_set("dup") {
  }
}
`,
		"shadow_dep/BUILD.gn": sentinel + `source_set("shadow_dep") {
}
`,
		"shadow_user/BUILD.gn": `fuchsia_package("pkg") {
  deps = [ "//shadow:dup" ]
}
`,
		// A cycle rejected for an unwired test must not be marked dead GN.
		"rej/a/BUILD.gn": `group("tests") {
  testonly = true
  deps = [ ":a_test" ]
}

` + sentinel + `source_set("a") {
  deps = [ "//rej/b" ]
}

go_test("a_test") {
}
`,
		"rej/b/BUILD.gn": sentinel + `source_set("b") {
  deps = [ "//rej/a" ]
}
`,
		// A directory blocked only by a READY directory (wave 2) has no dead
		// hand-written GN target, so it stays BLOCKED.
		"wave/top/BUILD.gn": sentinel + `source_set("top") {
  deps = [ "//wave/bot" ]
}
`,
		"wave/bot/BUILD.gn": sentinel + `source_set("bot") {
}
`,
		// Conditional live group + dead-eligible library sharing one label
		// must seed both branches live.
		"condlive/BUILD.gn": `if (is_fuchsia) {
  group("dual") {
  }
} else {
  static_library("dual") {
    deps = [ "//cl/x" ]
  }
}
`,
		"cl/x/BUILD.gn": sentinel + `source_set("x") {
}
`,
		// Conditional testonly group + library sharing one label must keep
		// medium confidence even when the library branch is visited second.
		"conddead/BUILD.gn": `if (is_fuchsia) {
  group("mix") {
    testonly = true
    deps = [ "//cd/x" ]
  }
} else {
  static_library("mix") {
    deps = [ "//cd/x" ]
  }
}
`,
		"cd/x/BUILD.gn": sentinel + `source_set("x") {
}
`,
		// A directory blocked by a sentinel file's top-level variable must
		// walk backward through the sentinel dir to its upstream dead caller.
		"fcaller/BUILD.gn": `group("grp") {
  testonly = true
  deps = [ "//fdir" ]
}
`,
		"fdir/BUILD.gn": `_shared = [ "//fdep" ]
rustc_library("dead_above") {
}

` + sentinel + `source_set("fdir") {
}
`,
		"fdep/BUILD.gn": sentinel + `source_set("fdep") {
}
`,
		// Glue that BUILD.bazel already defines, used by a board.
		"glue/BUILD.gn": `group("glue") {
  deps = [ ":glue_bin" ]
}

` + sentinel + `executable("glue_bin") {
}
`,
		"glue/BUILD.bazel": `group(name = "glue")

cc_binary(name = "glue_bin")
`,
		"boards/BUILD.gn": `group("board") {
  deps = [ "//glue" ]
}
`,
		// Only allowlisted component templates are dead-eligible;
		// assert_driver_components and component_config stay live.
		"comp/BUILD.gn": `fuchsia_component("dead_comp") {
  deps = [ "//comp_dead" ]
}

assert_driver_components("assert_drivers") {
  deps = [ "//comp_assert" ]
}

component_config("cfg") {
  deps = [ "//comp_cfg" ]
}
`,
		"comp_dead/BUILD.gn": sentinel + `source_set("comp_dead") {
}
`,
		"comp_assert/BUILD.gn": sentinel + `source_set("comp_assert") {
}
`,
		"comp_cfg/BUILD.gn": sentinel + `source_set("comp_cfg") {
}
`,
		// Sentinel dir sorting alphabetically before its dependent is
		// already mutated to BLOCKED_BY_DEAD_GN when markDead runs on the
		// dependent, and must still be traversed into DeadVia and DeadGN.
		"afcaller/BUILD.gn": `group("grp") {
  testonly = true
  deps = [ "//afdir" ]
}
`,
		"afdir/BUILD.gn": `_shared = [ "//bfdep" ]
rustc_library("dead_above") {
}

` + sentinel + `source_set("afdir") {
}
`,
		"bfdep/BUILD.gn": sentinel + `source_set("bfdep") {
}
`,
		// A READY sentinel dir with a dead file-scope variable must not be
		// added to DeadVia (it is not a blocked dir on the dead chain).
		"readyfile/BUILD.gn": `_shared = [ "//rfdep" ]
rustc_library("dead_above") {
}

` + sentinel + `source_set("readyfile") {
}
`,
		"rfdep/BUILD.gn": sentinel + `source_set("rfdep") {
}
`,
		// A Bazel rule importing @gn_targets//... depends on the GN glue
		// rather than replacing it, so it is not GlueInBazel.
		"gnbridge/BUILD.gn": `fuchsia_package("pkg") {
  deps = [ ":bin" ]
}

` + sentinel + `executable("bin") {
}
`,
		"gnbridge/BUILD.bazel": `fuchsia_prebuilt_package(
    name = "pkg",
    archive = "@gn_targets//gnbridge:pkg",
)
`,
		"gnbridge_user/BUILD.gn": `group("user") {
  deps = [ "//gnbridge:pkg" ]
}
`,
	})
	idx := load(t, root)
	reps := idx.ScanAll()
	roots := idx.Follow(reps, true, true)

	type result struct {
		State      State
		Confidence Confidence
		DeadGN     []DeadTarget
		DeadVia    []string
		Glue       []GlueTarget
	}
	got := map[string]result{}
	for _, r := range reps {
		got[r.Dir] = result{r.State, r.Confidence, r.DeadGN, r.DeadVia, r.GlueInBazel}
	}
	bundle := DeadTarget{Label: "//bundles:ex", Kind: "testonly group", Confidence: ConfidenceMedium}
	want := map[string]result{
		"bringup/dlog": {State: StateBlockedByDeadGN, Confidence: ConfidenceHigh, DeadGN: []DeadTarget{
			{Label: "//bringup/dlog:bootfs", Kind: "bootfs glue", Confidence: ConfidenceHigh},
		}},
		"ex/lib":     {State: StateBlockedByDeadGN, Confidence: ConfidenceMedium, DeadGN: []DeadTarget{bundle}},
		"ex/lib/sub": {State: StateBlockedByDeadGN, Confidence: ConfidenceMedium, DeadGN: []DeadTarget{bundle}, DeadVia: []string{"//ex/lib"}},
		"d/x": {State: StateBlockedByDeadGN, Confidence: ConfidenceHigh, DeadGN: []DeadTarget{
			{Label: "//dead:l", Kind: "library", Confidence: ConfidenceHigh},
		}},
		"dc/x": {State: StateBlockedByDeadGN, Confidence: ConfidenceMedium, DeadGN: []DeadTarget{
			{Label: "//deadchain:grp", Kind: "testonly group", Confidence: ConfidenceMedium},
			{Label: "//deadchain:helper", Kind: "library", Confidence: ConfidenceHigh},
		}},
		"un/x": {State: StateBlocked},
		"deadglue": {State: StateBlockedByDeadGN, Confidence: ConfidenceHigh, DeadGN: []DeadTarget{
			{Label: "//deadglue:bootfs", Kind: "bootfs glue", Confidence: ConfidenceHigh},
		}},
		"shadow":     {State: StateBlocked},
		"shadow_dep": {State: StateBlocked},
		"rej/a":      {State: StateBlocked},
		"rej/b":      {State: StateBlocked},
		"wave/top":   {State: StateReady},
		"wave/bot":   {State: StateBlocked},
		"cl/x":       {State: StateBlocked},
		"cd/x": {State: StateBlockedByDeadGN, Confidence: ConfidenceMedium, DeadGN: []DeadTarget{
			{Label: "//conddead:mix", Kind: "testonly group", Confidence: ConfidenceMedium},
		}},
		"fdir": {State: StateBlockedByDeadGN, Confidence: ConfidenceMedium, DeadGN: []DeadTarget{
			{Label: "//fcaller:grp", Kind: "testonly group", Confidence: ConfidenceMedium},
		}},
		"fdep": {State: StateBlockedByDeadGN, Confidence: ConfidenceMedium, DeadGN: []DeadTarget{
			{Label: "//fcaller:grp", Kind: "testonly group", Confidence: ConfidenceMedium},
			{Label: "//fdir:dead_above", Kind: "library", Confidence: ConfidenceHigh},
			{Label: "fdir/BUILD.gn (file scope)", Kind: "file scope", Confidence: ConfidenceHigh},
		}, DeadVia: []string{"//fdir"}},
		"live/x": {State: StateBlocked},
		"live/y": {State: StateBlocked},
		"f/x":    {State: StateBlocked},
		"g/x":    {State: StateBlocked},
		"glue": {State: StateBlocked, Glue: []GlueTarget{
			{Name: "glue", Template: "group", Consumers: []string{`boards/BUILD.gn:2 group("board")`}},
		}},
		"comp_dead": {State: StateBlockedByDeadGN, Confidence: ConfidenceHigh, DeadGN: []DeadTarget{
			{Label: "//comp:dead_comp", Kind: "component", Confidence: ConfidenceHigh},
		}},
		"comp_assert": {State: StateBlocked},
		"comp_cfg":    {State: StateBlocked},
		"afdir": {State: StateBlockedByDeadGN, Confidence: ConfidenceMedium, DeadGN: []DeadTarget{
			{Label: "//afcaller:grp", Kind: "testonly group", Confidence: ConfidenceMedium},
		}},
		"bfdep": {State: StateBlockedByDeadGN, Confidence: ConfidenceMedium, DeadGN: []DeadTarget{
			{Label: "//afcaller:grp", Kind: "testonly group", Confidence: ConfidenceMedium},
			{Label: "//afdir:dead_above", Kind: "library", Confidence: ConfidenceHigh},
			{Label: "afdir/BUILD.gn (file scope)", Kind: "file scope", Confidence: ConfidenceHigh},
		}, DeadVia: []string{"//afdir"}},
		"readyfile": {State: StateReady},
		"rfdep": {State: StateBlockedByDeadGN, Confidence: ConfidenceHigh, DeadGN: []DeadTarget{
			{Label: "//readyfile:dead_above", Kind: "library", Confidence: ConfidenceHigh},
			{Label: "readyfile/BUILD.gn (file scope)", Kind: "file scope", Confidence: ConfidenceHigh},
		}},
		"gnbridge": {State: StateBlocked},
	}
	if diff := cmp.Diff(want, got); diff != "" {
		t.Errorf("Follow() reports diff (-want +got):\n%s", diff)
	}
	wantRoots := []RootBlocker{
		{Root: "//app:lib [rustc_library]", Sole: 2, Total: 2},
		{Root: "//comp:assert_drivers [assert_driver_components]", Sole: 1, Total: 1},
		{Root: "//comp:cfg [component_config]", Sole: 1, Total: 1},
		{Root: "//condlive:dual [static_library]", Sole: 1, Total: 1},
		{Root: "//glue:glue [group]", Sole: 1, Total: 1},
		{Root: "//gnbridge:pkg [fuchsia_package]", Sole: 1, Total: 1},
		{Root: "//rej/a (BLOCKED cycle)", Sole: 1, Total: 1},
		{Root: "//rej/b (BLOCKED cycle)", Sole: 1, Total: 1},
		{Root: "//shadow:dup [rustc_library]", Sole: 1, Total: 1},
		{Root: "//shadow_user:pkg [fuchsia_package]", Sole: 1, Total: 1},
		{Root: "build/x.gni foo", Sole: 1, Total: 1},
		{Root: "fs/BUILD.gn (file scope)", Sole: 1, Total: 1},
		{Root: "unnamed/BUILD.gn (file scope)", Sole: 1, Total: 1},
	}
	if diff := cmp.Diff(wantRoots, roots); diff != "" {
		t.Errorf("Follow() roots diff (-want +got):\n%s", diff)
	}

	// Without apply, only the ranking is computed when rank is true.
	reps = idx.ScanAll()
	if diff := cmp.Diff(wantRoots, idx.Follow(reps, false, true)); diff != "" {
		t.Errorf("Follow(apply=false, rank=true) roots diff (-want +got):\n%s", diff)
	}
	for _, r := range reps {
		if r.State == StateBlockedByDeadGN || len(r.GlueInBazel) > 0 {
			t.Errorf("Follow(apply=false) changed //%s: %s %v", r.Dir, r.State, r.GlueInBazel)
		}
	}
	if got := idx.Follow(reps, false, false); got != nil {
		t.Errorf("Follow(apply=false, rank=false) = %v, want nil", got)
	}
}
