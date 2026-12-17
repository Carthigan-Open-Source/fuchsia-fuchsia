// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"errors"
	"fmt"
	"math"
	"slices"
	"strconv"
	"strings"

	"go.starlark.net/syntax"
)

// internalFxTestPackageRule is an internal rule identifier for an
// `fx_package()` with `test_components`, which is emitted as a GN
// `fuchsia_test_package()`. `fx_package()` targets without `test_components`
// have no GN equivalent. Because `$` is invalid in Starlark identifiers, user
// `BUILD.bazel` files can never invoke it directly.
const internalFxTestPackageRule = "$fx_test_package"

// internalFxTestComponentRule is an internal rule identifier for an
// `fx_test_component()` listed in the `test_components` of a converted
// `fx_package()` in the same file, which is emitted as a GN
// `fuchsia_test_component()`. Other `fx_test_component()` targets have no GN
// equivalent.
const internalFxTestComponentRule = "$fx_test_component"

// internalFxTestComponentWithExpectationsRule is an internal rule identifier
// for an `fx_test_component_with_expectations()` listed in the
// `test_components` of a converted `fx_package()` in the same file, which is
// emitted as a GN `fuchsia_test_component_with_expectations()`. Other
// `fx_test_component_with_expectations()` targets have no GN equivalent.
const internalFxTestComponentWithExpectationsRule = "$fx_test_component_with_expectations"

// internalFxUnittestComponentRule is an internal rule identifier for an
// `fx_unittest_component()` listed in the `test_components` of a converted
// `fx_package()` in the same file, which is emitted as a GN
// `fuchsia_unittest_component()`. Other `fx_unittest_component()` targets have
// no GN equivalent.
const internalFxUnittestComponentRule = "$fx_unittest_component"

// fxTestArg is the name of the internal argument that carries the
// `fx_test()` call for a converted `fx_package()`, so its test specs can be
// set on the GN `fuchsia_test_package()`.
const fxTestArg = "$fx_test"

// gnEnvironmentLabelPrefix is the Bazel package of the `fx_test_environment()`
// targets that mirror the environments in //build/testing/environments.gni
// under the same names.
const gnEnvironmentLabelPrefix = "//build/testing/environments:"

// resolveTestPackages prepares a parsed `BUILD.bazel` file so that test
// packages convert to GN:
//
//  1. Every un-skipped `fx_package()` with un-skipped `test_components` is
//     marked to be converted to a GN `fuchsia_test_package()`, and gets the
//     un-skipped `fx_test()` in the same file whose `package` refers to it.
//  2. Every un-skipped `fx_test_component()`,
//     `fx_test_component_with_expectations()`, or `fx_unittest_component()`
//     listed in the `test_components` of such an `fx_package()`, or of an
//     un-skipped `ctf_fx_package()`, is marked to be converted to its GN
//     counterpart. Any other test component in the same file listed in
//     `test_components` is an error.
//
// This must run before `resolveComponentTargets()`, which handles the
// manifests and `fx_packaged_binary()` deps of the marked components.
func resolveTestPackages(f *syntax.File, loadBearingSkips map[syntax.Stmt]bool) error {
	fxTests := map[string][]*syntax.CallExpr{}
	skippedFxTests := map[string][]syntax.Stmt{}
	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		if fn, ok := call.Fn.(*syntax.Ident); !ok || fn.Name != "fx_test" {
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}
		pkg, attrSkip, ok := callLocalLabelAttr(call, "package")
		if !ok || attrSkip {
			continue
		}
		name := strings.TrimPrefix(pkg, ":")
		if skip {
			skippedFxTests[name] = append(skippedFxTests[name], stmt)
			continue
		}
		fxTests[name] = append(fxTests[name], call)
	}

	// Maps the names of test components of converted packages to the
	// `test_type` of the package's `fx_test()`, if any.
	testComponents := map[string]string{}
	testComponentPackages := map[string]syntax.Stmt{}
	// The rule (`fx_package` or `ctf_fx_package`) of each entry in
	// `testComponentPackages`, for error messages.
	testComponentPackageRules := map[string]string{}
	// Test components listed only by `ctf_fx_package()`s so far. Those have
	// no `fx_test()`, so they don't constrain the `test_type`.
	ctfOnlyTestComponents := map[string]bool{}
	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok || (fn.Name != "fx_package" && fn.Name != ctfFxPackageRule) {
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}
		if skip {
			// A skipped fx_package is load-bearing if removing the skip would
			// either convert test_components or fail unskippedTestComponents.
			if fn.Name == "fx_package" {
				if components, err := unskippedTestComponents(call); err != nil || len(components) > 0 {
					loadBearingSkips[stmt] = true
				}
			}
			continue
		}
		components, err := unskippedTestComponents(call)
		if err != nil {
			return stmtError(stmt, err)
		}
		if len(components) == 0 {
			continue
		}
		if fn.Name == ctfFxPackageRule {
			// `ctfFxPackageToGN()` converts the package itself.
			for _, c := range components {
				cName, ok := strings.CutPrefix(c, ":")
				if !ok {
					continue
				}
				if _, ok := testComponents[cName]; !ok {
					testComponents[cName] = ""
					testComponentPackages[cName] = stmt
					testComponentPackageRules[cName] = ctfFxPackageRule
					ctfOnlyTestComponents[cName] = true
				}
			}
			continue
		}
		name, _ := callStringAttr(call, "name")
		tests := fxTests[name]
		if len(tests) > 1 {
			return stmtError(stmt, fmt.Errorf("fx_package %q is the package of %d fx_test targets, but its GN copy can only have the test specs of one; use # @bazel2gn:skip and write the GN copy by hand", name, len(tests)))
		}
		// GN only supports `test_type` on `fuchsia_test_component()`, so
		// `fx_test(test_type = ...)` is set on each test component instead.
		var testType string
		call.Fn.(*syntax.Ident).Name = internalFxTestPackageRule
		for _, testStmt := range skippedFxTests[name] {
			loadBearingSkips[testStmt] = true
		}
		if len(tests) == 1 {
			call.Args = append(call.Args, &syntax.BinaryExpr{
				X:  &syntax.Ident{Name: fxTestArg},
				Op: syntax.EQ,
				Y:  tests[0],
			})
			if tt, ok := unskippedCallStringAttr(tests[0], "test_type"); ok {
				testType = tt
			}
		}
		for _, c := range components {
			if !strings.HasPrefix(c, ":") {
				if testType != "" {
					return stmtError(stmt, fmt.Errorf("fx_package %q has test component %q from another package, so the test_type of its fx_test can't be set on it in GN; use # @bazel2gn:skip and write the GN copy by hand", name, c))
				}
				continue
			}
			cName := strings.TrimPrefix(c, ":")
			if prev, ok := testComponents[cName]; ok && prev != testType && !ctfOnlyTestComponents[cName] {
				return stmtError(stmt, fmt.Errorf("test component %q is in fx_packages whose fx_tests have different test_type (%q and %q), but its GN copy can only have one; use # @bazel2gn:skip and write the GN copy by hand", c, prev, testType))
			}
			testComponents[cName] = testType
			testComponentPackages[cName] = stmt
			testComponentPackageRules[cName] = "fx_package"
			delete(ctfOnlyTestComponents, cName)
		}
	}

	resolved := map[string]bool{}
	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok {
			continue
		}
		var internalRule string
		switch fn.Name {
		case "fx_test_component":
			internalRule = internalFxTestComponentRule
		case "fx_test_component_with_expectations":
			internalRule = internalFxTestComponentWithExpectationsRule
		case "fx_unittest_component":
			internalRule = internalFxUnittestComponentRule
		default:
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}
		if skip {
			continue
		}
		name, _ := callStringAttr(call, "name")
		testType, ok := testComponents[name]
		if !ok {
			continue
		}
		resolved[name] = true
		ruleName := fn.Name
		fn.Name = internalRule
		if testType == "" {
			continue
		}
		if own, ok := unskippedCallStringAttr(call, "test_type"); ok {
			if own != testType {
				return stmtError(stmt, fmt.Errorf("%s %q test_type %q conflicts with test_type %q of its fx_test", ruleName, name, own, testType))
			}
			continue
		}
		call.Args = append(call.Args, &syntax.BinaryExpr{
			X:  &syntax.Ident{Name: "test_type"},
			Op: syntax.EQ,
			Y:  &syntax.Literal{Token: syntax.STRING, Raw: strconv.Quote(testType), Value: testType},
		})
	}

	// Every same-file test component of a converted package must be converted
	// too, or the GN package would refer to a target that doesn't exist.
	for name := range testComponents {
		if !resolved[name] {
			pkgStmt := testComponentPackages[name]
			return stmtError(pkgStmt, fmt.Errorf("test component \":%s\" isn't an un-skipped fx_test_component, fx_test_component_with_expectations, or fx_unittest_component in the same BUILD.bazel, so bazel2gn can't convert it to GN; use # @bazel2gn:skip on the %s and write the GN copy by hand", name, testComponentPackageRules[name]))
		}
	}
	return nil
}

// unskippedTestComponents returns the labels in the un-skipped
// `test_components` of an `fx_package()` call, skipping elements annotated
// with `# @bazel2gn:skip`.
func unskippedTestComponents(call *syntax.CallExpr) ([]string, error) {
	for _, arg := range call.Args {
		name, ok := attrName(arg)
		if !ok || name != "test_components" {
			continue
		}
		skip, err := hasSkipAnnotation(arg)
		if err != nil {
			return nil, err
		}
		if skip {
			return nil, nil
		}
		listExpr, ok := unwrapParenExpr(arg.(*syntax.BinaryExpr).Y).(*syntax.ListExpr)
		if !ok {
			return nil, fmt.Errorf("expected list literal for fx_package test_components, got %T; use # @bazel2gn:skip and write the GN copy by hand", arg.(*syntax.BinaryExpr).Y)
		}
		var labels []string
		for _, elm := range listExpr.List {
			skip, err := hasSkipAnnotation(elm)
			if err != nil {
				return nil, err
			}
			if skip {
				continue
			}
			label, err := localTargetLabelValue(elm)
			if err != nil {
				return nil, fmt.Errorf("fx_package test_components: %v", err)
			}
			labels = append(labels, label)
		}
		return labels, nil
	}
	return nil, nil
}

// fxTestPackageToGN converts an `fx_package()` with `test_components` (and
// the `fx_test()` for it in the same file, if any) to a GN
// `fuchsia_test_package()`.
//
// Like for `fx_unittest_package()`, the GN package name has a `-gn` suffix so
// both copies can be published to the same package repository.
//
// Only the attributes that have a direct GN equivalent are supported. Other
// attributes are errors, so tests using them need `# @bazel2gn:skip` and a
// hand-written GN copy.
func fxTestPackageToGN(call *syntax.CallExpr) ([]string, error) {
	var name, packageName string
	var testComponents, components, resources, subpackages, renamedSubpackages, visArg *syntax.BinaryExpr
	// Build-time package validation attributes (`validate_elf_binaries` maps
	// to `!disable_elf_binaries_checks` in GN; `validate_structured_config` has
	// the same name and meaning in both).
	var validateElfBinaries, validateStructuredConfig *syntax.BinaryExpr
	var fxTest *syntax.CallExpr

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return nil, fmt.Errorf("fx_package only accepts keyword arguments, got %T", arg)
		}
		shouldSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return nil, fmt.Errorf("failed to check skip annotation: %v", err)
		}
		if shouldSkip {
			continue
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return nil, fmt.Errorf("expected identifier for argument name, got %T", binaryExpr.X)
		}

		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("fx_package name: %v", err)
			}
		case "package_name":
			packageName, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("fx_package package_name: %v", err)
			}
		case "test_components":
			testComponents = binaryExpr
		case "components":
			components = binaryExpr
		case "resources":
			resources = binaryExpr
		case "subpackages":
			subpackages = binaryExpr
		case "renamed_subpackages":
			renamedSubpackages = binaryExpr
		case "validate_elf_binaries":
			validateElfBinaries = binaryExpr
		case "validate_structured_config":
			validateStructuredConfig = binaryExpr
		case "visibility":
			visArg = binaryExpr
		case fxTestArg:
			fxTest = binaryExpr.Y.(*syntax.CallExpr)
		case "tags", "testonly":
			// GN test packages are always testonly, and Bazel tags have no GN
			// meaning for test packages.
		default:
			return nil, fmt.Errorf("bazel2gn doesn't support attribute %q of fx_package with test_components; use # @bazel2gn:skip and write the GN copy by hand", ident.Name)
		}
	}

	if name == "" {
		return nil, errors.New("missing `name` attribute in fx_package")
	}
	if testComponents == nil {
		return nil, fmt.Errorf("missing `test_components` attribute in fx_package %q", name)
	}
	if packageName == "" {
		packageName = name
	}

	var depsArg *syntax.BinaryExpr
	switch {
	case components != nil && resources != nil:
		cList, cOk := unwrapParenExpr(components.Y).(*syntax.ListExpr)
		rList, rOk := unwrapParenExpr(resources.Y).(*syntax.ListExpr)
		if cOk && rOk {
			depsArg = attrExpr("deps", &syntax.ListExpr{
				List: append(slices.Clone(cList.List), rList.List...),
			})
		} else {
			depsArg = attrExpr("deps", &syntax.BinaryExpr{
				X:  components.Y,
				Op: syntax.PLUS,
				Y:  resources.Y,
			})
		}
	case components != nil:
		depsArg = components
	case resources != nil:
		depsArg = resources
	}

	body := []string{fmt.Sprintf("package_name = %s", strconv.Quote(packageName+gnTestPackageNameSuffix))}
	for _, attr := range []struct {
		gnName string
		arg    *syntax.BinaryExpr
	}{
		{"test_components", testComponents},
		// GN `fuchsia_test_package()` takes non-test components and package
		// resources in `deps`.
		{"deps", depsArg},
		{"subpackages", subpackages},
	} {
		if attr.arg == nil {
			continue
		}
		lines, err := exprToGN(attr.arg.Y, []transformer{bazelDepToGN})
		if err != nil {
			return nil, fmt.Errorf("converting fx_package %q %s: %v", name, attr.gnName, err)
		}
		lines[0] = attr.gnName + " = " + lines[0]
		body = append(body, lines...)
	}

	if renamedSubpackages != nil {
		lines, err := renamedSubpackagesToGN(renamedSubpackages.Y)
		if err != nil {
			return nil, fmt.Errorf("converting fx_package %q renamed_subpackages: %v", name, err)
		}
		body = append(body, lines...)
	}

	if validateElfBinaries != nil {
		rhs, ok := unwrapParenExpr(validateElfBinaries.Y).(*syntax.Ident)
		if !ok || (rhs.Name != "True" && rhs.Name != "False") {
			return nil, fmt.Errorf("fx_package %q validate_elf_binaries must be True or False; use # @bazel2gn:skip and write the GN copy by hand", name)
		}
		body = append(body, fmt.Sprintf("disable_elf_binaries_checks = %t", rhs.Name == "False"))
	}
	if validateStructuredConfig != nil {
		rhs, ok := unwrapParenExpr(validateStructuredConfig.Y).(*syntax.Ident)
		if !ok || (rhs.Name != "True" && rhs.Name != "False") {
			return nil, fmt.Errorf("fx_package %q validate_structured_config must be True or False; use # @bazel2gn:skip and write the GN copy by hand", name)
		}
		body = append(body, fmt.Sprintf("validate_structured_config = %t", rhs.Name == "True"))
	}

	if fxTest != nil {
		testSpecs, err := fxTestSpecsToGN(fxTest)
		if err != nil {
			return nil, err
		}
		body = append(body, testSpecs...)
	}

	if visArg != nil {
		lines, err := attrAssignmentToGN(visArg, "fx_package", nil /*compiledActionOutputs*/, false /*appendDeps*/, false /*hasWithUnitTests*/)
		if err != nil {
			return nil, fmt.Errorf("converting fx_package visibility: %v", err)
		}
		body = append(body, lines...)
	}

	ret := []string{fmt.Sprintf("fuchsia_test_package(%s) {", strconv.Quote(name))}
	ret = append(ret, indent(body, 1)...)
	ret = append(ret, "}")
	return ret, nil
}

// renamedSubpackagesToGN converts a Bazel `renamed_subpackages` attribute
// (a `string_keyed_label_dict` literal or `select()` of dict literals) to GN's
// `renameable_subpackages` list of `{ name = ..., package = ... }` scopes.
func renamedSubpackagesToGN(expr syntax.Expr) ([]string, error) {
	unwrapped := unwrapParenExpr(expr)
	if isSelectCall(unwrapped) {
		return selectWithConverterToGN(
			"renameable_subpackages",
			"=",
			unwrapped.(*syntax.CallExpr),
			renamedSubpackagesDictExprToGN,
		)
	}
	dictExpr, ok := unwrapped.(*syntax.DictExpr)
	if !ok {
		return nil, fmt.Errorf("expected dictionary literal or select() for renamed_subpackages, got %T", expr)
	}
	lines, err := renamedSubpackagesDictExprToGN(dictExpr)
	if err != nil {
		return nil, err
	}
	if len(lines) == 2 && lines[0] == "[" && lines[1] == "]" {
		return nil, nil
	}
	lines[0] = "renameable_subpackages = " + lines[0]
	return lines, nil
}

// renamedSubpackagesDictExprToGN converts a Bazel `renamed_subpackages`
// dictionary literal expression to a GN list expression of `{ name, package }`
// scopes.
func renamedSubpackagesDictExprToGN(expr syntax.Expr) ([]string, error) {
	dictExpr, ok := unwrapParenExpr(expr).(*syntax.DictExpr)
	if !ok {
		return nil, fmt.Errorf("expected dictionary literal for renamed_subpackages, got %T", expr)
	}

	ret := []string{"["}
	for _, entry := range dictExpr.List {
		dictEntry, ok := entry.(*syntax.DictEntry)
		if !ok {
			return nil, fmt.Errorf("unexpected node type in renamed_subpackages dictionary entry: %T", entry)
		}

		skipped := false
		for _, node := range []syntax.Node{dictEntry, dictEntry.Key, dictEntry.Value} {
			shouldSkip, err := hasSkipAnnotation(node)
			if err != nil {
				return nil, fmt.Errorf("failed to check skip annotation: %v", err)
			}
			if shouldSkip {
				skipped = true
				break
			}
		}
		if skipped {
			continue
		}

		subpkgName, err := stringLiteralValue(dictEntry.Key)
		if err != nil {
			return nil, fmt.Errorf("renamed_subpackages key: %v", err)
		}
		if subpkgName == "" {
			return nil, errors.New("renamed_subpackages key must not be empty")
		}

		pkgGN, err := renamedSubpackageLabelToGN(dictEntry)
		if err != nil {
			return nil, fmt.Errorf("renamed_subpackages value for %q: %v", subpkgName, err)
		}

		scope := []string{
			"{",
			indentPrefix + fmt.Sprintf("name = %s", gnQuoteLiteral(subpkgName)),
			indentPrefix + fmt.Sprintf("package = %s", pkgGN),
			"},",
		}
		ret = append(ret, indent(scope, 1)...)
	}

	ret = append(ret, "]")
	return ret, nil
}

// renamedSubpackageLabelToGN converts the package label value of a
// `renamed_subpackages` dict entry to a GN expression, handling
// `# @bazel2gn:raw_overwrite:` and `# @bazel2gn:path_overwrite:` annotations
// and applying `bazelDepToGN`.
func renamedSubpackageLabelToGN(entry *syntax.DictEntry) (string, error) {
	if raw, ok := overwrittenRawOnAny(entry, entry.Value); ok {
		return raw, nil
	}
	if path, ok := overwrittenPathOnAny(entry, entry.Value); ok {
		return gnQuote(path), nil
	}
	label, err := stringLiteralValue(entry.Value)
	if err != nil {
		return "", err
	}
	if label == "" {
		return "", errors.New("subpackage label must not be empty")
	}
	lit := &syntax.Literal{
		Token: syntax.STRING,
		Raw:   gnQuoteLiteral(label),
		Value: label,
	}
	transformed, err := bazelDepToGN(lit)
	if err != nil {
		return "", err
	}
	return transformed.(*syntax.Literal).Raw, nil
}

// logSettingsToGN returns the `log_settings` scope of GN `test_specs` for the
// given severities, either of which may be empty to leave it unset.
func logSettingsToGN(maxSeverity, minSeverity string) []string {
	lines := []string{"log_settings = {"}
	if maxSeverity != "" {
		lines = append(lines, indentPrefix+fmt.Sprintf("max_severity = %s", strconv.Quote(maxSeverity)))
	}
	if minSeverity != "" {
		lines = append(lines, indentPrefix+fmt.Sprintf("min_severity = %s", strconv.Quote(minSeverity)))
	}
	return append(lines, "}")
}

// wrapTestSpecs wraps GN `test_specs` entries into a `test_specs = { ... }`
// block, or returns nil when no entries are set.
func wrapTestSpecs(specs []string) []string {
	if len(specs) == 0 {
		return nil
	}
	ret := []string{"test_specs = {"}
	ret = append(ret, indent(specs, 1)...)
	return append(ret, "}")
}

// intLiteralValue returns the int64 value of a Starlark integer literal,
// supporting optional parentheses and unary `+` / `-` operators.
func intLiteralValue(expr syntax.Expr) (int64, error) {
	expr = unwrapParenExpr(expr)
	if unary, ok := expr.(*syntax.UnaryExpr); ok && (unary.Op == syntax.PLUS || unary.Op == syntax.MINUS) {
		val, err := intLiteralValue(unary.X)
		if err != nil {
			return 0, err
		}
		if unary.Op == syntax.MINUS {
			if val == math.MinInt64 {
				return 0, errors.New("integer literal overflows int64")
			}
			return -val, nil
		}
		return val, nil
	}
	lit, ok := expr.(*syntax.Literal)
	if !ok {
		return 0, fmt.Errorf("expected an integer literal, got %T", expr)
	}
	if lit.Token != syntax.INT {
		return 0, fmt.Errorf("expected an integer literal, got %s", strings.TrimSpace(lit.Raw))
	}
	val, ok := lit.Value.(int64)
	if !ok {
		return 0, fmt.Errorf("integer literal %s overflows int64", strings.TrimSpace(lit.Raw))
	}
	return val, nil
}

// nonNegativeIntSpecToGN validates a non-negative integer `fx_test()` spec
// attribute (such as `parallel` or `package_resolution_timeout_secs`), returning
// 0 when the Bazel default (0) should be omitted from GN `test_specs`.
func nonNegativeIntSpecToGN(expr syntax.Expr, attr string) (int64, error) {
	val, err := intLiteralValue(expr)
	if err != nil {
		return 0, err
	}
	if val < 0 {
		return 0, fmt.Errorf("%s must be non-negative, got %d", attr, val)
	}
	return val, nil
}

type fxTestSpecBuilder struct {
	specs            []string
	maxLogSeverity   string
	minLogSeverity   string
	logSettingsIndex int
}

func newFxTestSpecBuilder() *fxTestSpecBuilder {
	return &fxTestSpecBuilder{logSettingsIndex: -1}
}

func (b *fxTestSpecBuilder) handleAttr(attrName string, rhs syntax.Expr, errTarget, skipHint string) (bool, error) {
	switch attrName {
	case "max_log_severity", "min_log_severity":
		severity, err := stringLiteralValue(rhs)
		if err != nil {
			return true, fmt.Errorf("%s %s: %v", errTarget, attrName, err)
		}
		if attrName == "max_log_severity" {
			b.maxLogSeverity = severity
		} else {
			b.minLogSeverity = severity
		}
		if b.logSettingsIndex < 0 {
			b.logSettingsIndex = len(b.specs)
		}
		return true, nil
	case "parallel", "package_resolution_timeout_secs":
		val, err := nonNegativeIntSpecToGN(rhs, attrName)
		if err != nil {
			return true, fmt.Errorf("%s %s: %v; %s", errTarget, attrName, err, skipHint)
		}
		if val > 0 {
			b.specs = append(b.specs, fmt.Sprintf("%s = %d", attrName, val))
		}
		return true, nil
	case "build_only", "create_no_exception_channel":
		ident, ok := unwrapParenExpr(rhs).(*syntax.Ident)
		if !ok || (ident.Name != "True" && ident.Name != "False") {
			return true, fmt.Errorf("%s %s must be True or False", errTarget, attrName)
		}
		if ident.Name == "True" {
			b.specs = append(b.specs, fmt.Sprintf("%s = true", attrName))
		}
		return true, nil
	case "environments":
		envs, err := fxTestEnvironmentsToGN(rhs)
		if err != nil {
			return true, fmt.Errorf("%s environments: %v; %s", errTarget, err, skipHint)
		}
		b.specs = append(b.specs, "environments = [")
		for _, env := range envs {
			b.specs = append(b.specs, indentPrefix+env+",")
		}
		b.specs = append(b.specs, "]")
		return true, nil
	default:
		return false, nil
	}
}

func (b *fxTestSpecBuilder) toGN() []string {
	specs := b.specs
	if b.logSettingsIndex >= 0 {
		// GN takes both severities in a single `log_settings` scope, which goes
		// where the first of them appeared so that output order follows the
		// Bazel attribute order like the other specs.
		specs = slices.Insert(specs, b.logSettingsIndex, logSettingsToGN(b.maxLogSeverity, b.minLogSeverity)...)
	}
	return wrapTestSpecs(specs)
}

// fxTestSpecsToGN converts the attributes of an `fx_test()` call to the
// `test_specs` of a GN `fuchsia_test_package()`.
func fxTestSpecsToGN(call *syntax.CallExpr) ([]string, error) {
	testName, _ := callStringAttr(call, "name")
	errTarget := fmt.Sprintf("fx_test %q", testName)
	const skipHint = "use # @bazel2gn:skip on the fx_package and write the GN copy by hand"
	specBuilder := newFxTestSpecBuilder()
	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return nil, fmt.Errorf("fx_test %q only accepts keyword arguments, got %T", testName, arg)
		}
		shouldSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return nil, fmt.Errorf("failed to check skip annotation: %v", err)
		}
		if shouldSkip {
			continue
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return nil, fmt.Errorf("expected identifier for argument name, got %T", binaryExpr.X)
		}
		if handled, err := specBuilder.handleAttr(ident.Name, binaryExpr.Y, errTarget, skipHint); handled {
			if err != nil {
				return nil, err
			}
			continue
		}
		switch ident.Name {
		case "test_type":
			// Set on each test component by `resolveTestPackages()`.
			if _, err := stringLiteralValue(binaryExpr.Y); err != nil {
				return nil, fmt.Errorf("fx_test %q test_type: %v; %s", testName, err, skipHint)
			}
		case "name", "package", "tags", "testonly", "visibility":
			// These don't affect the GN test specs.
		default:
			return nil, fmt.Errorf("bazel2gn doesn't support attribute %q of fx_test %q; %s", ident.Name, testName, skipHint)
		}
	}
	return specBuilder.toGN(), nil
}

// fxTestEnvironmentsToGN converts a list literal of
// `//build/testing/environments:<env>` labels to the names of the same
// environments in //build/testing/environments.gni.
func fxTestEnvironmentsToGN(expr syntax.Expr) ([]string, error) {
	listExpr, ok := unwrapParenExpr(expr).(*syntax.ListExpr)
	if !ok {
		return nil, fmt.Errorf("expected list literal, got %T", expr)
	}
	var envs []string
	for _, elm := range listExpr.List {
		label, err := stringLiteralValue(elm)
		if err != nil {
			return nil, err
		}
		env, ok := strings.CutPrefix(label, gnEnvironmentLabelPrefix)
		if !ok || env == "" {
			return nil, fmt.Errorf("only environments in %q have GN equivalents, got %q", strings.TrimSuffix(gnEnvironmentLabelPrefix, ":"), label)
		}
		envs = append(envs, env)
	}
	return envs, nil
}

// fxUnittestComponentToGN converts an `fx_unittest_component()` listed in the
// `test_components` of a converted `fx_package()` to a GN
// `fuchsia_unittest_component()`, which generates the same manifest.
func fxUnittestComponentToGN(call *syntax.CallExpr) ([]string, error) {
	var name string
	var body []string
	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return nil, fmt.Errorf("fx_unittest_component only accepts keyword arguments, got %T", arg)
		}
		shouldSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return nil, fmt.Errorf("failed to check skip annotation: %v", err)
		}
		if shouldSkip {
			continue
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return nil, fmt.Errorf("expected identifier for argument name, got %T", binaryExpr.X)
		}
		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("fx_unittest_component name: %v", err)
			}
		case "component_name", "test_type":
			val, err := stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("fx_unittest_component %s: %v", ident.Name, err)
			}
			body = append(body, fmt.Sprintf("%s = %s", ident.Name, strconv.Quote(val)))
		case "binary":
			lines, err := exprToGN(&syntax.ListExpr{List: []syntax.Expr{binaryExpr.Y}}, []transformer{bazelDepToGN})
			if err != nil {
				return nil, fmt.Errorf("converting fx_unittest_component binary: %v", err)
			}
			lines[0] = "deps = " + lines[0]
			body = append(body, lines...)
		case "visibility":
			lines, err := attrAssignmentToGN(binaryExpr, "fx_unittest_component", nil /*compiledActionOutputs*/, false /*appendDeps*/, false /*hasWithUnitTests*/)
			if err != nil {
				return nil, fmt.Errorf("converting fx_unittest_component visibility: %v", err)
			}
			body = append(body, lines...)
		case "tags", "testonly":
			// GN test components are always testonly, and Bazel tags have no
			// GN meaning for test components.
		default:
			return nil, fmt.Errorf("bazel2gn doesn't support attribute %q of fx_unittest_component; use # @bazel2gn:skip on the fx_package and write the GN copy by hand", ident.Name)
		}
	}
	if name == "" {
		return nil, errors.New("missing `name` attribute in fx_unittest_component")
	}
	ret := []string{fmt.Sprintf("fuchsia_unittest_component(%s) {", strconv.Quote(name))}
	ret = append(ret, indent(body, 1)...)
	ret = append(ret, "}")
	return ret, nil
}
