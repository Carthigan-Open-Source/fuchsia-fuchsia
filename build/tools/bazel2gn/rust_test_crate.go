// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"fmt"
	"path"
	"slices"
	"strings"

	"go.starlark.net/syntax"
)

// rustTestRules are the Bazel Rust test rules that can test the crate of
// another target through the `crate` attribute.
var rustTestRules = map[string]bool{
	"rustc_test":      true,
	"host_rustc_test": true,
}

// procMacroRules are the Bazel rules for proc-macro crates.
var procMacroRules = map[string]bool{
	"rustc_proc_macro": true,
	"rust_proc_macro":  true,
}

// icuRustRules are the ICU flavor-aware Bazel Rust rules whose `icu_deps`,
// `icu_public_deps`, `icu_link_deps`, and implicit `//src/lib/icu:lib` +
// `//src/lib/icu:version` config must be materialized
// when a `rustc_test` / `host_rustc_test` tests them via `crate`.
var icuRustRules = map[string]bool{
	"icu_rustc_binary":    true,
	"icu_rustc_library":   true,
	"icu_rustc_staticlib": true,
}

// rustSharedLibWithPublicDepsRules are Bazel Rust shared-library rules whose
// `public_deps` are native link dependencies that must be propagated as
// `link_deps` when a `rustc_test` / `host_rustc_test` tests them via `crate`.
var rustSharedLibWithPublicDepsRules = map[string]bool{
	"fuchsia_rust_dso": true,
	"rust_driver":      true,
	"rustc_cdylib":     true,
	"rustc_dylib":      true,
}

// fuchsiaRustDsoImplicitDeps are the implicit Rust dependencies added by
// `fuchsia_rust_dso()` in `//src/lib/dso/fuchsia_dso.bzl` and `.gni`. When a
// `rustc_test` compiles a `fuchsia_rust_dso` crate via `crate = ":<dso>"`, the
// inlined GN `rustc_test()` must include these dependencies explicitly.
var fuchsiaRustDsoImplicitDeps = []string{
	"//src/lib/fuchsia",
	"//src/lib/dso/rust",
	"//sdk/rust/zx",
}

// rustBinaryRules are the Bazel rules for Rust binary crates. In Bazel, a
// `rustc_binary` defaults `crate_root` to `src/main.rs`, and a `rustc_test`
// with `crate = ":<bin>"` inherits that crate root. In GN, however,
// `rustc_test()` has no `crate` attribute and defaults `source_root` to
// `src/lib.rs`, so `bazel2gn` must explicitly emit `source_root = "src/main.rs"`
// when inlining a binary crate into `rustc_test()`.
var rustBinaryRules = map[string]bool{
	"icu_rustc_binary":       true,
	"rustc_binary":           true,
	"rust_binary":            true,
	"rustc_binary_host_tool": true,
}

// genericRustCrateNames are generic Rust target/crate names whose unit test
// binaries (`<name>_test`, `<name>_lib_test`, `<name>_bin_test`,
// `<name>_host_test`, etc.) collide in `${root_out_dir}` across packages when
// no package-specific `name` or `crate_name` is set.
var genericRustCrateNames = map[string]bool{
	"a":                  true,
	"bin":                true,
	"bin_with_fake_time": true,
	"client":             true,
	"common":             true,
	"core":               true,
	"driver":             true,
	"fidl":               true,
	"framework":          true,
	"lib":                true,
	"main":               true,
	"parser":             true,
	"rust":               true,
	"server":             true,
	"test":               true,
	"test_lib":           true,
	"test_util":          true,
	"testing":            true,
	"tests":              true,
	"util":               true,
	"utils":              true,
	"validator":          true,
}

// crateAttrs are attributes that a Rust test with `crate` takes from the
// target named by `crate` instead of from the test, like rules_rust's
// `rust_test()` does. rules_rust ignores the test's own `edition`.
var crateAttrs = map[string]bool{
	"srcs":       true,
	"crate_root": true,
	"edition":    true,
	"rustc_env":  true,
}

// crateListAttrs are list attributes that a Rust test with `crate` gets from
// both the crate and the test itself, like rules_rust's `rust_test()` does.
var crateListAttrs = map[string]bool{
	"deps":            true,
	"proc_macro_deps": true,
	"link_deps":       true,
	"compile_data":    true,
}

// inlineRustTestCrates rewrites Rust tests that use `crate = ":foo"` to
// instead set the attributes they inherit from `foo` explicitly.
//
// A Bazel Rust test can compile the sources of another Rust target with
// `crate`, but GN's `rustc_test()` has no such attribute, so the GN copy of
// the test needs the sources, deps and other attributes of that target. Only
// targets defined in the same file are supported.
func inlineRustTestCrates(f *syntax.File) error {
	targets := map[string]*syntax.CallExpr{}
	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		name, ok := callStringAttr(call, "name")
		if !ok {
			continue
		}
		if fn, ok := call.Fn.(*syntax.Ident); ok && fn.Name == "ffx_plugin" {
			if execCrate := ffxPluginExecCrate(call, name); execCrate != nil {
				targets[name] = execCrate
			}
			targets[name+"_args"] = ffxPluginArgsCrate(call, name)
			continue
		}
		if fn, ok := call.Fn.(*syntax.Ident); ok && fn.Name == "rust_driver" {
			targets[name+"_cdylib"] = call
		}
		if fn, ok := call.Fn.(*syntax.Ident); ok && fn.Name == "icu_rustc_binary" {
			targets[name+".bin"] = call
		}
		if fn, ok := call.Fn.(*syntax.Ident); ok && fn.Name == "rustc_proc_macro" {
			targets[name+".actual"] = call
		}
		if fn, ok := call.Fn.(*syntax.Ident); ok && fn.Name == "rustc_dylib" {
			targets[name+".dylib"] = call
		}
		targets[name] = call
	}

	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok || !rustTestRules[fn.Name] || bazelRuleToGNTemplate[fn.Name] == noGNEquivalent {
			continue
		}
		if skip, err := hasSkipAnnotation(stmt); err != nil || skip {
			continue
		}
		crateIdx := -1
		for i, arg := range call.Args {
			if skip, err := hasSkipAnnotation(arg); err != nil || skip {
				continue
			}
			if attr, ok := attrName(arg); ok && attr == "crate" {
				crateIdx = i
			}
		}
		if crateIdx < 0 {
			continue
		}
		crate, err := stringLiteralValue(call.Args[crateIdx].(*syntax.BinaryExpr).Y)
		if err != nil {
			return stmtError(stmt, fmt.Errorf("crate attribute of %s: %v", fn.Name, err))
		}
		if !strings.HasPrefix(crate, ":") {
			return stmtError(stmt, fmt.Errorf("bazel2gn only supports a crate attribute that names a target in the same BUILD.bazel, got %q; use # @bazel2gn:skip and write the GN copy by hand", crate))
		}
		crateCall, ok := targets[strings.TrimPrefix(crate, ":")]
		if !ok {
			return stmtError(stmt, fmt.Errorf("crate %q of %s is not defined in the same BUILD.bazel", crate, fn.Name))
		}

		testArgs := map[string]*syntax.BinaryExpr{}
		for _, arg := range call.Args {
			if skip, err := hasSkipAnnotation(arg); err != nil || skip {
				continue
			}
			if attr, ok := attrName(arg); ok {
				testArgs[attr] = arg.(*syntax.BinaryExpr)
			}
		}
		crateCall = prepareCrateForInlining(crateCall, testArgs["deps"])
		cfn, isIdent := crateCall.Fn.(*syntax.Ident)
		isIcuCrate := isIdent && icuRustRules[cfn.Name]
		isCrateListAttr := func(attr string) bool {
			return crateListAttrs[attr] || (isIcuCrate && attr == "data")
		}

		var newArgs []syntax.Expr
		for _, arg := range crateCall.Args {
			attr, ok := attrName(arg)
			if !ok || !(crateAttrs[attr] || isCrateListAttr(attr)) {
				continue
			}
			crateArg := arg.(*syntax.BinaryExpr)
			if skip, err := hasSkipAnnotation(crateArg); err != nil || skip {
				continue
			}
			testArg, inTest := testArgs[attr]
			switch {
			case !inTest:
				newArgs = append(newArgs, crateArg)
			case isCrateListAttr(attr):
				merged := *testArg
				merged.Y = &syntax.BinaryExpr{X: crateArg.Y, Op: syntax.PLUS, Y: testArg.Y}
				newArgs = append(newArgs, &merged)
			case attr == "rustc_env":
				return stmtError(stmt, fmt.Errorf("bazel2gn doesn't support setting rustc_env on both %s and its crate %q; use # @bazel2gn:skip and write the GN copy by hand", fn.Name, crate))
			default:
				newArgs = append(newArgs, crateArg)
			}
		}
		crateArgs := crateArgNames(crateCall)
		// When `crate` points to a Rust binary that relies on Bazel's default
		// `crate_root` (`src/main.rs`), explicitly set `crate_root = "src/main.rs"`
		// (which converts to `source_root = "src/main.rs"` in GN) so GN's
		// `rustc_test()` does not fall back to its own `src/lib.rs` default.
		if isIdent && rustBinaryRules[cfn.Name] && !crateArgs["crate_root"] && testArgs["crate_root"] == nil {
			newArgs = append(newArgs, attrExpr("crate_root", stringLiteral("src/main.rs")))
		}
		for i, arg := range call.Args {
			if i == crateIdx {
				continue
			}
			// The crate's value wins, or was merged into a list above.
			if attr, ok := attrName(arg); ok && (crateAttrs[attr] || isCrateListAttr(attr)) && crateArgs[attr] {
				continue
			}
			newArgs = append(newArgs, arg)
		}
		// GN's `rustc_macro()` adds this config to its own unit tests, because
		// rustc only links the `proc_macro` crate into proc-macro crates.
		if isIdent && procMacroRules[cfn.Name] {
			newArgs = append(newArgs, attrExpr("build_flags", &syntax.ListExpr{
				List: []syntax.Expr{stringLiteral("//build/config/rust:proc_macro_test")},
			}))
		}
		// ICU Rust targets set `RUST_ICU_MAJOR_VERSION_NUMBER` via `//src/lib/icu:version` in GN.
		if isIcuCrate {
			newArgs = appendBuildFlag(newArgs, "//src/lib/icu:version")
		}
		call.Args = newArgs
	}
	return nil
}

func appendBuildFlag(args []syntax.Expr, flagLabel string) []syntax.Expr {
	flag := stringLiteral(flagLabel)
	for i, arg := range args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			continue
		}
		if attr, ok := attrName(arg); ok && attr == "build_flags" {
			copied := *arg.(*syntax.BinaryExpr)
			copied.Y = appendToListExpr(copied.Y, flag)
			args[i] = &copied
			return args
		}
	}
	return append(args, attrExpr("build_flags", &syntax.ListExpr{List: []syntax.Expr{flag}}))
}

// prepareCrateForInlining returns a synthetic crate call with rule-specific
// implicit dependencies and native link dependencies materialized so
// `inlineRustTestCrates` propagates them into the generated GN `rustc_test()`.
//
// In particular:
//   - `fuchsia_rust_dso()` implicitly adds `fuchsiaRustDsoImplicitDeps` to
//     `deps`; any of those not already present as string literals in the
//     crate's `deps` or the test's `deps` are appended.
//   - `rustc_cdylib()`, `rustc_dylib()`, and `fuchsia_rust_dso()` treat
//     `public_deps` as native link dependencies; any un-skipped `public_deps`
//     are folded into `link_deps`.
//   - `icu_rustc_library()`, `icu_rustc_binary()`, and `icu_rustc_staticlib()`
//     fold `icu_deps` + `icu_public_deps` into `deps`, and `icu_link_deps` +
//     `//src/lib/icu:lib` into `link_deps`.
func prepareCrateForInlining(crateCall *syntax.CallExpr, testDeps *syntax.BinaryExpr) *syntax.CallExpr {
	cfn, ok := crateCall.Fn.(*syntax.Ident)
	if !ok {
		return crateCall
	}
	if icuRustRules[cfn.Name] {
		return prepareIcuCrateForInlining(crateCall)
	}
	if cfn.Name != "fuchsia_rust_dso" && !rustSharedLibWithPublicDepsRules[cfn.Name] {
		return crateCall
	}

	var crateDepsArg, linkDepsArg, pubDepsArg *syntax.BinaryExpr
	for _, arg := range crateCall.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			continue
		}
		attr, ok := attrName(arg)
		if !ok {
			continue
		}
		kv := arg.(*syntax.BinaryExpr)
		switch attr {
		case "deps":
			crateDepsArg = kv
		case "link_deps":
			linkDepsArg = kv
		case "public_deps":
			pubDepsArg = kv
		}
	}

	var missingImplicitDeps []syntax.Expr
	if cfn.Name == "fuchsia_rust_dso" {
		existing := map[string]bool{}
		if crateDepsArg != nil {
			collectLiteralLabels(crateDepsArg.Y, existing)
		}
		if testDeps != nil {
			collectLiteralLabels(testDeps.Y, existing)
		}
		for _, dep := range fuchsiaRustDsoImplicitDeps {
			if !existing[normalizeLabel(dep)] {
				missingImplicitDeps = append(missingImplicitDeps, stringLiteral(dep))
			}
		}
	}

	foldPublicDeps := rustSharedLibWithPublicDepsRules[cfn.Name] && pubDepsArg != nil
	if len(missingImplicitDeps) == 0 && !foldPublicDeps {
		return crateCall
	}

	var args []syntax.Expr
	addedDeps := false
	for _, arg := range crateCall.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			args = append(args, arg)
			continue
		}
		attr, ok := attrName(arg)
		if !ok {
			args = append(args, arg)
			continue
		}
		kv := arg.(*syntax.BinaryExpr)
		switch {
		case attr == "deps" && len(missingImplicitDeps) > 0:
			copied := *kv
			copied.Y = concatListExpr(kv.Y, &syntax.ListExpr{List: missingImplicitDeps})
			args = append(args, &copied)
			addedDeps = true
		case attr == "link_deps" && foldPublicDeps:
			copied := *kv
			copied.Y = concatListExpr(kv.Y, pubDepsArg.Y)
			args = append(args, &copied)
		case attr == "public_deps" && foldPublicDeps:
			if linkDepsArg == nil {
				args = append(args, renameAttrExpr(kv, "link_deps"))
			}
		default:
			args = append(args, arg)
		}
	}
	if len(missingImplicitDeps) > 0 && !addedDeps {
		args = append(args, attrExpr("deps", &syntax.ListExpr{List: missingImplicitDeps}))
	}
	return &syntax.CallExpr{Fn: crateCall.Fn, Args: args}
}

func prepareIcuCrateForInlining(crateCall *syntax.CallExpr) *syntax.CallExpr {
	var depsExpr, linkDepsExpr syntax.Expr
	var otherArgs []syntax.Expr

	for _, arg := range crateCall.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			otherArgs = append(otherArgs, arg)
			continue
		}
		attr, ok := attrName(arg)
		if !ok {
			otherArgs = append(otherArgs, arg)
			continue
		}
		kv := arg.(*syntax.BinaryExpr)
		switch attr {
		case "deps", "icu_deps", "icu_public_deps":
			if depsExpr == nil {
				depsExpr = kv.Y
			} else {
				depsExpr = concatListExpr(depsExpr, kv.Y)
			}
		case "link_deps", "icu_link_deps":
			if linkDepsExpr == nil {
				linkDepsExpr = kv.Y
			} else {
				linkDepsExpr = concatListExpr(linkDepsExpr, kv.Y)
			}
		default:
			otherArgs = append(otherArgs, arg)
		}
	}

	icuLib := &syntax.ListExpr{List: []syntax.Expr{stringLiteral("//src/lib/icu:lib")}}
	if linkDepsExpr == nil {
		linkDepsExpr = icuLib
	} else {
		existing := map[string]bool{}
		collectLiteralLabels(linkDepsExpr, existing)
		if !existing[normalizeLabel("//src/lib/icu:lib")] {
			linkDepsExpr = concatListExpr(linkDepsExpr, icuLib)
		}
	}

	if depsExpr != nil {
		otherArgs = append(otherArgs, attrExpr("deps", depsExpr))
	}
	otherArgs = append(otherArgs, attrExpr("link_deps", linkDepsExpr))
	return &syntax.CallExpr{Fn: crateCall.Fn, Args: otherArgs}
}

func collectLiteralLabels(expr syntax.Expr, out map[string]bool) {
	switch e := unwrapParenExpr(expr).(type) {
	case *syntax.ListExpr:
		for _, elem := range e.List {
			if skip, err := hasSkipAnnotation(elem); err != nil || skip {
				continue
			}
			if val, err := stringLiteralValue(elem); err == nil {
				out[normalizeLabel(val)] = true
			}
		}
	case *syntax.BinaryExpr:
		if e.Op == syntax.PLUS {
			collectLiteralLabels(e.X, out)
			collectLiteralLabels(e.Y, out)
		}
	}
}

func normalizeLabel(label string) string {
	pkg, target, ok := strings.Cut(label, ":")
	if ok && pkg != "" && path.Base(pkg) == target {
		return pkg
	}
	return label
}

func concatListExpr(a, b syntax.Expr) syntax.Expr {
	la, oka := unwrapParenExpr(a).(*syntax.ListExpr)
	lb, okb := unwrapParenExpr(b).(*syntax.ListExpr)
	if oka && okb {
		combined := make([]syntax.Expr, 0, len(la.List)+len(lb.List))
		combined = append(combined, la.List...)
		combined = append(combined, lb.List...)
		return &syntax.ListExpr{List: combined}
	}
	return &syntax.BinaryExpr{X: a, Op: syntax.PLUS, Y: b}
}

// ffxPluginExecCrate returns a synthetic call representing the `<name>`
// execution crate defined by `ffx_plugin(name = "<name>")`, which implicitly
// depends on `:<name>_args`, or nil if the plugin has no `srcs` (pure
// subcommand suite).
func ffxPluginExecCrate(call *syntax.CallExpr, name string) *syntax.CallExpr {
	argsDep := stringLiteral(":" + name + "_args")
	var args []syntax.Expr
	hasSrcs := false
	hasDeps := false
	for _, arg := range call.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			continue
		}
		attr, ok := attrName(arg)
		if !ok {
			continue
		}
		kv := arg.(*syntax.BinaryExpr)
		switch attr {
		case "srcs":
			if !isEmptyListExpr(kv.Y) {
				hasSrcs = true
			}
		case "deps":
			hasDeps = true
			copied := *kv
			copied.Y = appendToListExpr(copied.Y, argsDep)
			args = append(args, &copied)
			continue
		}
		args = append(args, arg)
	}
	if !hasSrcs {
		return nil
	}
	if !hasDeps {
		args = append(args, attrExpr("deps", &syntax.ListExpr{List: []syntax.Expr{argsDep}}))
	}
	return &syntax.CallExpr{Fn: call.Fn, Args: args}
}

// ffxPluginArgsCrate returns a synthetic call representing the `<name>_args`
// crate defined by `ffx_plugin(name = "<name>")`.
func ffxPluginArgsCrate(call *syntax.CallExpr, name string) *syntax.CallExpr {
	var args []syntax.Expr
	var depsArg *syntax.BinaryExpr
	hasCrateRoot := false
	hasPluginDeps := false
	for _, arg := range call.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			continue
		}
		attr, ok := attrName(arg)
		if !ok {
			continue
		}
		kv := arg.(*syntax.BinaryExpr)
		switch attr {
		case "args_srcs":
			args = append(args, renameAttrExpr(kv, "srcs"))
		case "args_crate_root":
			hasCrateRoot = true
			args = append(args, renameAttrExpr(kv, "crate_root"))
		case "edition":
			args = append(args, arg)
		case "args_deps":
			depsArg = renameAttrExpr(kv, "deps")
		case "plugin_deps":
			if !isEmptyListExpr(kv.Y) {
				hasPluginDeps = true
			}
		}
	}
	if !hasCrateRoot {
		args = append(args, attrExpr("crate_root", stringLiteral("src/args.rs")))
	}
	if hasPluginDeps {
		subCmdDep := stringLiteral(":" + name + "_sub_command")
		if depsArg != nil {
			depsArg.Y = appendToListExpr(depsArg.Y, subCmdDep)
		} else {
			depsArg = attrExpr("deps", &syntax.ListExpr{List: []syntax.Expr{subCmdDep}})
		}
	}
	if depsArg != nil {
		args = append(args, depsArg)
	}
	return &syntax.CallExpr{Fn: call.Fn, Args: args}
}

func renameAttrExpr(kv *syntax.BinaryExpr, name string) *syntax.BinaryExpr {
	copied := *kv
	copied.X = &syntax.Ident{Name: name}
	return &copied
}

func isEmptyListExpr(expr syntax.Expr) bool {
	list, ok := unwrapParenExpr(expr).(*syntax.ListExpr)
	return ok && len(list.List) == 0
}

func attrExpr(name string, val syntax.Expr) *syntax.BinaryExpr {
	return &syntax.BinaryExpr{
		X:  &syntax.Ident{Name: name},
		Op: syntax.EQ,
		Y:  val,
	}
}

func stringLiteral(val string) *syntax.Literal {
	return &syntax.Literal{
		Token: syntax.STRING,
		Raw:   fmt.Sprintf("%q", val),
		Value: val,
	}
}

func appendToListExpr(expr syntax.Expr, elem syntax.Expr) syntax.Expr {
	if list, ok := unwrapParenExpr(expr).(*syntax.ListExpr); ok {
		return &syntax.ListExpr{List: append(slices.Clone(list.List), elem)}
	}
	return &syntax.BinaryExpr{
		X:  expr,
		Op: syntax.PLUS,
		Y:  &syntax.ListExpr{List: []syntax.Expr{elem}},
	}
}

// crateArgNames returns the names of the attributes set on a call, except
// those marked with `# @bazel2gn:skip`.
func crateArgNames(call *syntax.CallExpr) map[string]bool {
	names := map[string]bool{}
	for _, arg := range call.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			continue
		}
		if attr, ok := attrName(arg); ok {
			names[attr] = true
		}
	}
	return names
}

// callOfStmt returns the call expression of a top-level target definition.
func callOfStmt(stmt syntax.Stmt) (*syntax.CallExpr, bool) {
	exprStmt, ok := stmt.(*syntax.ExprStmt)
	if !ok {
		return nil, false
	}
	call, ok := exprStmt.X.(*syntax.CallExpr)
	return call, ok
}

// attrName returns the attribute name of a `name = value` call argument.
func attrName(arg syntax.Expr) (string, bool) {
	binaryExpr, ok := arg.(*syntax.BinaryExpr)
	if !ok || binaryExpr.Op != syntax.EQ {
		return "", false
	}
	ident, ok := binaryExpr.X.(*syntax.Ident)
	if !ok {
		return "", false
	}
	return ident.Name, true
}

// callStringAttr returns the value of a string literal attribute of a call.
func callStringAttr(call *syntax.CallExpr, name string) (string, bool) {
	for _, arg := range call.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			continue
		}
		if attr, ok := attrName(arg); ok && attr == name {
			val, err := stringLiteralValue(arg.(*syntax.BinaryExpr).Y)
			return val, err == nil
		}
	}
	return "", false
}

func isGenericRustTestOutputName(name string) bool {
	s := strings.ReplaceAll(name, "-", "_")
	for _, suffix := range []string{"_lib_test", "_bin_test", "_dylib_test", "_staticlib_test", "_host_test", "_test"} {
		if before, ok := strings.CutSuffix(s, suffix); ok {
			s = before
			break
		}
	}
	return genericRustCrateNames[s]
}

// validateRustTestOutputName rejects `rustc_test` and `host_rustc_test`
// targets whose effective GN binary output name is an undisambiguated generic
// name (such as `lib_test`, `bin_test`, `core_test`, etc.) that would collide
// in `${root_out_dir}` across packages.
func validateRustTestOutputName(call *syntax.CallExpr, rawAttrs []string) error {
	fn, ok := call.Fn.(*syntax.Ident)
	if !ok || !rustTestRules[fn.Name] {
		return nil
	}
	for _, raw := range rawAttrs {
		if strings.HasPrefix(strings.TrimSpace(raw), "output_name") {
			return nil
		}
	}
	name, _ := callStringAttr(call, "name")
	outputName := strings.ReplaceAll(name, "-", "_")
	if cn, ok := callStringAttr(call, "crate_name"); ok && cn != "" {
		outputName = strings.ReplaceAll(cn, "-", "_")
	}
	if !attrsToOmitByRules[fn.Name]["binary_name"] {
		if bn, ok := callStringAttr(call, "binary_name"); ok && bn != "" {
			outputName = strings.ReplaceAll(bn, "-", "_")
		}
	}
	if isGenericRustTestOutputName(outputName) {
		return fmt.Errorf("%s(name = %q) resolves to generic GN test binary name %q in ${root_out_dir}, which collides across packages; use a package-specific name or set crate_name", fn.Name, name, outputName)
	}
	return nil
}

// stringLiteralValue returns the value of a Starlark string literal.
func stringLiteralValue(expr syntax.Expr) (string, error) {
	lit, ok := unwrapParenExpr(expr).(*syntax.Literal)
	if !ok {
		return "", fmt.Errorf("expected a string literal, got %T", expr)
	}
	val, ok := lit.Value.(string)
	if !ok {
		return "", fmt.Errorf("expected a string literal, got %s", strings.TrimSpace(lit.Raw))
	}
	return val, nil
}
