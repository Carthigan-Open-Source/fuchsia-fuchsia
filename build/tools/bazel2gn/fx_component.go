// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"errors"
	"fmt"
	"path"
	"regexp"
	"slices"
	"strconv"
	"strings"

	"go.starlark.net/syntax"
)

// internalRenamedBinaryRule is an internal rule identifier used when an
// `fx_packaged_binary()` target referenced by an `fx_component()` installs its
// binary at a non-default destination and must be emitted as a GN
// `renamed_binary()` target. Because `$` is invalid in Starlark identifiers,
// user `BUILD.bazel` files can never invoke it directly.
const internalRenamedBinaryRule = "$renamed_binary"

var (
	allowedFxComponentManifestAttrs = map[string]bool{
		"name":                   true,
		"manifest":               true,
		"component_name":         true,
		"includes":               true,
		"restricted_features":    true,
		"testonly":               true,
		"visibility":             true,
		"tags":                   true,
		"target_compatible_with": true,
		generatedDepsAttr:        true,
	}

	// `fx_compiled_manifest()` accepts the same attributes as
	// `fx_component_manifest()`, plus `output_name`.
	allowedFxCompiledManifestAttrs = map[string]bool{
		"name":                   true,
		"manifest":               true,
		"component_name":         true,
		"includes":               true,
		"output_name":            true,
		"restricted_features":    true,
		"testonly":               true,
		"visibility":             true,
		"tags":                   true,
		"target_compatible_with": true,
		generatedDepsAttr:        true,
	}

	allowedFxComponentAttrs = map[string]bool{
		"name":                   true,
		"compiled_manifest":      true,
		"check_includes":         true,
		"deps":                   true,
		"testonly":               true,
		"visibility":             true,
		"tags":                   true,
		"target_compatible_with": true,
	}

	// `fx_test_component()` accepts the same attributes as `fx_component()`,
	// plus `test_type`.
	allowedFxTestComponentAttrs = mustMergeAllowedAttrs(allowedFxComponentAttrs, map[string]bool{
		"test_type": true,
	})

	// `fx_test_component_with_expectations()` sets `check_includes` internally
	// and configures `component_name` on its manifest target instead.
	allowedFxTestComponentWithExpectationsAttrs = map[string]bool{
		"name":                               true,
		"compiled_manifest":                  true,
		"expectations":                       true,
		"treatment_of_cases_with_error_logs": true,
		"test_type":                          true,
		"deps":                               true,
		"testonly":                           true,
		"visibility":                         true,
		"tags":                               true,
		"target_compatible_with":             true,
	}

	allowedErrorLogsTreatments = map[string]bool{
		"SKIP_CASES_WITH_ERROR_LOGS":     true,
		"RUN_ONLY_CASES_WITH_ERROR_LOGS": true,
	}

	allowedFxPackagedBinaryAttrs = map[string]bool{
		"name":                   true,
		"binary":                 true,
		"binary_name":            true,
		"install_root":           true,
		"testonly":               true,
		"visibility":             true,
		"tags":                   true,
		"target_compatible_with": true,
	}

	allowedIcuRenamedBinaryAttrs = map[string]bool{
		"name":                   true,
		"binary":                 true,
		"dest":                   true,
		"gn_source":              true,
		"testonly":               true,
		"visibility":             true,
		"tags":                   true,
		"target_compatible_with": true,
	}

	rawOutputNameRE = regexp.MustCompile(`^\s*output_name\s*=\s*"([^"]+)"\s*$`)
)

// isFxManifestRule returns whether `rule` compiles a component manifest that
// GN targets can pass to `get_target_outputs()`.
func isFxManifestRule(rule string) bool {
	return rule == "fx_component_manifest" ||
		rule == "fx_component_manifest_with_expectations" ||
		rule == "fx_compiled_manifest"
}

// prepareFxCompiledManifest validates a Bazel `fx_compiled_manifest()` call and
// rewrites it in place before converting it to GN `cm()`.
//
// GN `cm()` has no `component_name`, so this replaces `component_name` and
// `output_name` with the `output_name` and `config_values_package_path` that
// the Bazel rule uses, so both build systems produce the same `.cm` file at
// the same path relative to the target's output directory.
func prepareFxCompiledManifest(call *syntax.CallExpr) error {
	var name, componentName, outputName string
	hasManifest := false
	newArgs := make([]syntax.Expr, 0, len(call.Args)+2)
	insertIdx := -1

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return fmt.Errorf("fx_compiled_manifest only accepts keyword arguments, got %T", arg)
		}
		shouldSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return fmt.Errorf("failed to check skip annotation: %v", err)
		}
		if shouldSkip {
			newArgs = append(newArgs, arg)
			continue
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return fmt.Errorf("expected identifier for argument name, got %T", binaryExpr.X)
		}
		if !allowedFxCompiledManifestAttrs[ident.Name] {
			return fmt.Errorf("bazel2gn doesn't support attribute %q of fx_compiled_manifest; use # @bazel2gn:skip and write the GN copy by hand", ident.Name)
		}
		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return fmt.Errorf("fx_compiled_manifest name: %v", err)
			}
		case "manifest":
			hasManifest = true
			newArgs = append(newArgs, arg)
			insertIdx = len(newArgs)
			continue
		case "component_name":
			componentName, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return fmt.Errorf("fx_compiled_manifest component_name: %v", err)
			}
			continue
		case "output_name":
			outputName, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return fmt.Errorf("fx_compiled_manifest output_name: %v", err)
			}
			continue
		}
		newArgs = append(newArgs, arg)
	}

	if name == "" {
		return errors.New("missing `name` attribute in fx_compiled_manifest")
	}
	if !hasManifest {
		return fmt.Errorf("missing `manifest` attribute in fx_compiled_manifest %q", name)
	}
	if componentName == "" {
		componentName = name
	}
	if outputName == "" {
		// LINT.IfChange(fx_compiled_manifest_output_name)
		outputName = fmt.Sprintf("cml/%s/%s.cm", name, componentName)
		// LINT.ThenChange(//build/bazel/rules/components/fx_component.bzl:fx_compiled_manifest_output_name)
	}
	generated := []syntax.Expr{
		attrExpr("output_name", stringLiteral(outputName)),
		// `compile_component_manifest()` always passes `--config-package-path`.
		attrExpr("config_values_package_path", stringLiteral("meta/"+componentName+".cvf")),
	}
	call.Args = append(newArgs[:insertIdx:insertIdx], append(generated, newArgs[insertIdx:]...)...)
	return nil
}

// validateFxComponentManifest validates a Bazel `fx_component_manifest()` or
// `fx_component_manifest_with_expectations()` call before converting it to GN.
func validateFxComponentManifest(call *syntax.CallExpr) error {
	rule := "fx_component_manifest"
	if fn, ok := call.Fn.(*syntax.Ident); ok {
		rule = fn.Name
	}
	var name string
	hasManifest := false

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return fmt.Errorf("%s only accepts keyword arguments, got %T", rule, arg)
		}
		shouldSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return fmt.Errorf("failed to check skip annotation: %v", err)
		}
		if shouldSkip {
			continue
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return fmt.Errorf("expected identifier for argument name, got %T", binaryExpr.X)
		}
		if !allowedFxComponentManifestAttrs[ident.Name] {
			return fmt.Errorf("bazel2gn doesn't support attribute %q of %s; use # @bazel2gn:skip and write the GN copy by hand", ident.Name, rule)
		}
		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return fmt.Errorf("%s name: %v", rule, err)
			}
		case "manifest":
			hasManifest = true
		}
	}

	if name == "" {
		return fmt.Errorf("missing `name` attribute in %s", rule)
	}
	if !hasManifest {
		return fmt.Errorf("missing `manifest` attribute in %s %q", rule, name)
	}
	return nil
}

// validateFxComponent validates a Bazel `fx_component()`,
// `fx_test_component()`, or `fx_test_component_with_expectations()` call before
// converting it to GN.
func validateFxComponent(call *syntax.CallExpr) error {
	rule := "fx_component"
	allowedAttrs := allowedFxComponentAttrs
	if fn, ok := call.Fn.(*syntax.Ident); ok {
		switch fn.Name {
		case internalFxTestComponentRule:
			rule = "fx_test_component"
			allowedAttrs = allowedFxTestComponentAttrs
		case internalFxTestComponentWithExpectationsRule:
			rule = "fx_test_component_with_expectations"
			allowedAttrs = allowedFxTestComponentWithExpectationsAttrs
		}
	}
	var name string
	var compiledManifestExpr, treatmentExpr syntax.Expr
	hasExpectations := false

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return fmt.Errorf("%s only accepts keyword arguments, got %T", rule, arg)
		}
		shouldSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return fmt.Errorf("failed to check skip annotation: %v", err)
		}
		if shouldSkip {
			continue
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return fmt.Errorf("expected identifier for argument name, got %T", binaryExpr.X)
		}
		if !allowedAttrs[ident.Name] {
			return fmt.Errorf("bazel2gn doesn't support attribute %q of %s; use # @bazel2gn:skip and write the GN copy by hand", ident.Name, rule)
		}
		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return fmt.Errorf("%s name: %v", rule, err)
			}
		case "compiled_manifest":
			compiledManifestExpr = binaryExpr.Y
		case "expectations":
			hasExpectations = true
		case "treatment_of_cases_with_error_logs":
			treatmentExpr = binaryExpr.Y
		}
	}

	if name == "" {
		return fmt.Errorf("missing `name` attribute in %s", rule)
	}
	if compiledManifestExpr == nil {
		return fmt.Errorf("missing `compiled_manifest` attribute in %s %q", rule, name)
	}
	if rule == "fx_test_component_with_expectations" && !hasExpectations {
		return fmt.Errorf("missing `expectations` attribute in %s %q", rule, name)
	}
	if treatmentExpr != nil {
		if lit, ok := unwrapParenExpr(treatmentExpr).(*syntax.Literal); ok {
			treatment, err := stringLiteralValue(lit)
			if err != nil {
				return fmt.Errorf("%s treatment_of_cases_with_error_logs: %v", rule, err)
			}
			if !allowedErrorLogsTreatments[treatment] {
				return fmt.Errorf("invalid treatment_of_cases_with_error_logs %q in %s %q", treatment, rule, name)
			}
		}
	}

	cmTarget, err := localTargetLabelValue(compiledManifestExpr)
	if err != nil {
		return fmt.Errorf("%s %q compiled_manifest: %v", rule, name, err)
	}
	if !strings.HasPrefix(cmTarget, ":") {
		return fmt.Errorf("%s %q compiled_manifest %q must refer to a target in the same BUILD file (\":<target>\") because GN calls get_target_outputs(cm_label); use # @bazel2gn:skip and write the GN copy by hand", rule, name, cmTarget)
	}
	return nil
}

// isConvertedFxComponentRule returns whether `rule` is converted to a GN
// `fuchsia_component()`, `fuchsia_test_component()`, or
// `fuchsia_test_component_with_expectations()`.
func isConvertedFxComponentRule(rule string) bool {
	return rule == "fx_component" ||
		rule == internalFxTestComponentRule ||
		rule == internalFxTestComponentWithExpectationsRule
}

// mustMergeAllowedAttrs returns the union of the allowed attribute sets.
func mustMergeAllowedAttrs(sets ...map[string]bool) map[string]bool {
	ret := map[string]bool{}
	for _, set := range sets {
		for k, v := range set {
			if _, ok := ret[k]; ok {
				panic(fmt.Sprintf("duplicate allowed attribute %q", k))
			}
			ret[k] = v
		}
	}
	return ret
}

// localTargetLabelValue returns the effective GN label string of a literal
// expression (accounting for `# @bazel2gn:path_overwrite:` if present).
func localTargetLabelValue(expr syntax.Expr) (string, error) {
	unwrapped := unwrapParenExpr(expr)
	if lit, ok := unwrapped.(*syntax.Literal); ok {
		if overwritten, hasOverwrite := overwrittenPath(lit); hasOverwrite {
			return overwritten, nil
		}
	}
	return stringLiteralValue(unwrapped)
}

type packagedBinaryRecord struct {
	stmt        *syntax.ExprStmt
	call        *syntax.CallExpr
	skipped     bool
	emittedName bool
}

// resolveComponentTargets prepares a parsed `BUILD.bazel` file so component
// manifests and converted component targets (see `resolveTestPackages()`)
// convert cleanly to GN:
//
//  1. Skips any `fx_component_manifest()` or
//     `fx_component_manifest_with_expectations()` statement referenced via
//     `compiled_manifest` only by an unconverted test component or a skipped
//     component in the same file when not referenced by any un-skipped
//     converted component, `fuchsia_structured_config_rust_lib()`, or
//     `fuchsia_structured_config_cpp_elf_lib()`.
//  2. Hoists any manifest statement that appears after an earlier converted
//     component, `fuchsia_structured_config_rust_lib()`, or
//     `fuchsia_structured_config_cpp_elf_lib()` referencing it via
//     `:manifest`, since GN's `get_target_outputs(cm_label)` requires the
//     manifest target to be evaluated earlier in `BUILD.gn`.
//  3. Resolves `fx_packaged_binary()` targets referenced by converted
//     component `deps` (or package `resources` / `data_deps`): unwrapping
//     directly to `:<binary>` when `install_root + binary_name` matches the GN
//     target's default distribution destination (e.g. `"bin/<output_name>"`
//     for executables, including `fx_cc_test_binary()`, `"lib/<output_name>.so"`
//     for `cc_binary` / `fx_cc_binary` with `linkshared = True`, or
//     `"lib/<shared_lib_name>"` for `fx_cc_shared_library`, `rustc_cdylib`,
//     `fuchsia_cc_dso`, and `fuchsia_rust_dso`), or rewriting the
//     `fx_packaged_binary()` into a GN `renamed_binary()` target otherwise
//     (when supported by the rule).
func resolveComponentTargets(f *syntax.File) error {
	return resolveComponentTargetsWithConfig(f, nil)
}

func resolveComponentTargetsWithConfig(f *syntax.File, cfg *Config) error {
	if err := checkCompiledManifestConsumers(f); err != nil {
		return err
	}
	if err := skipBazelOnlyComponentManifests(f); err != nil {
		return err
	}
	if err := hoistComponentManifests(f); err != nil {
		return err
	}
	if err := resolveCmcMergeTargets(f); err != nil {
		return err
	}

	gnBins, err := indexGNBinariesWithConfig(f, cfg)
	if err != nil {
		return err
	}

	pkgBins := map[string]*packagedBinaryRecord{}
	varStmts := map[string]*syntax.AssignStmt{}
	for _, stmt := range f.Stmts {
		if assign, ok := stmt.(*syntax.AssignStmt); ok {
			if skip, err := hasSkipAnnotation(assign); err != nil {
				return err
			} else if !skip {
				if ident, ok := assign.LHS.(*syntax.Ident); ok {
					varStmts[ident.Name] = assign
				}
			}
			continue
		}
		exprStmt, ok := stmt.(*syntax.ExprStmt)
		if !ok {
			continue
		}
		call, ok := exprStmt.X.(*syntax.CallExpr)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok || fn.Name != "fx_packaged_binary" {
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}
		name, ok := callStringAttr(call, "name")
		if !ok || name == "" {
			continue
		}
		pkgBins[name] = &packagedBinaryRecord{
			stmt:    exprStmt,
			call:    call,
			skipped: skip,
		}
	}

	visitedVars := map[string]bool{}
	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok {
			continue
		}
		var targetAttrs []string
		switch {
		case isConvertedFxComponentRule(fn.Name) || fn.Name == "icu_fuchsia_component" || fn.Name == "fuzzer_component":
			targetAttrs = []string{"deps"}
		case fn.Name == "fx_unittest_package" || fn.Name == "fuzzer_package" || fn.Name == internalFxTestPackageRule || fn.Name == "fuchsia_package_resource_collection":
			targetAttrs = []string{"resources"}
		case isResourceRule(fn.Name):
			targetAttrs = []string{"data_deps"}
		default:
			if ruleCfg, ok := cfg.lookupRule(fn.Name); ok && len(ruleCfg.UnwrapPackagedBinaryAttrs) > 0 {
				targetAttrs = ruleCfg.UnwrapPackagedBinaryAttrs
			} else {
				continue
			}
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}
		if skip {
			continue
		}
		compName, _ := callStringAttr(call, "name")
		for _, arg := range call.Args {
			argSkip, err := hasSkipAnnotation(arg)
			if err != nil {
				return err
			}
			if argSkip {
				continue
			}
			attr, ok := attrName(arg)
			if !ok || !slices.Contains(targetAttrs, attr) {
				continue
			}
			kv := arg.(*syntax.BinaryExpr)
			rewritten, err := resolveComponentDepsExpr(kv.Y, compName, pkgBins, gnBins, varStmts, visitedVars)
			if err != nil {
				return stmtError(stmt, err)
			}
			kv.Y = rewritten
		}
	}

	if err := resolveIcuRenamedBinaries(f, gnBins); err != nil {
		return err
	}

	return nil
}

func resolveIcuRenamedBinaries(f *syntax.File, gnBins map[string]gnBinaryOutput) error {
	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok || fn.Name != "icu_renamed_binary" {
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return stmtError(stmt, err)
		}
		if skip {
			continue
		}
		if err := prepareIcuRenamedBinary(call, gnBins); err != nil {
			return stmtError(stmt, err)
		}
	}
	return nil
}

func prepareIcuRenamedBinary(call *syntax.CallExpr, gnBins map[string]gnBinaryOutput) error {
	// Already prepared by `resolveIcuRenamedBinaries()`.
	for _, arg := range call.Args {
		if attr, ok := attrName(arg); ok && attr == "icu_source_deps" {
			return nil
		}
	}

	var name, binaryLabel, dest, gnSource string
	var binaryArg, destArg, testonlyArg *syntax.BinaryExpr
	var trailingArgs []syntax.Expr
	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return fmt.Errorf("icu_renamed_binary only accepts keyword arguments, got %T", arg)
		}
		argSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return err
		}
		if argSkip {
			continue
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return fmt.Errorf("expected identifier for argument name in icu_renamed_binary, got %T", binaryExpr.X)
		}
		if !allowedIcuRenamedBinaryAttrs[ident.Name] {
			return fmt.Errorf("bazel2gn doesn't support attribute %q of icu_renamed_binary; use # @bazel2gn:skip and write the GN copy by hand", ident.Name)
		}
		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return fmt.Errorf("icu_renamed_binary name: %v", err)
			}
		case "binary":
			binaryLabel, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return fmt.Errorf("icu_renamed_binary %q binary: %v", name, err)
			}
			binaryArg = binaryExpr
		case "dest":
			dest, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return fmt.Errorf("icu_renamed_binary %q dest: %v", name, err)
			}
			destArg = binaryExpr
		case "gn_source":
			gnSource, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return fmt.Errorf("icu_renamed_binary %q gn_source: %v", name, err)
			}
		case "testonly":
			testonlyArg = binaryExpr
		case "visibility", "tags", "target_compatible_with":
			trailingArgs = append(trailingArgs, binaryExpr)
		}
	}
	if name == "" {
		return errors.New("missing `name` attribute in icu_renamed_binary")
	}
	if binaryArg == nil || binaryLabel == "" {
		return fmt.Errorf("missing `binary` attribute in icu_renamed_binary %q", name)
	}
	if destArg == nil || dest == "" {
		return fmt.Errorf("missing `dest` attribute in icu_renamed_binary %q", name)
	}
	if strings.HasPrefix(dest, "/") {
		return fmt.Errorf("icu_renamed_binary %q dest %q must be a relative package path (must not start with \"/\")", name, dest)
	}

	if strings.HasPrefix(binaryLabel, ":") {
		// GN `icu_renamed_binary()` expects `<source>.icu_<flavor>_<commit>`
		// outputs, but GN `icu_rustc_binary()` writes
		// `<output_name>_icu_<flavor>_<commit>`, so only `icu_executable()`
		// sources are supported.
		if gnOut, ok := gnBins[strings.TrimPrefix(binaryLabel, ":")]; ok && gnOut.ruleName == "icu_rustc_binary" {
			return fmt.Errorf("icu_renamed_binary %q binary %q is an icu_rustc_binary; only icu_executable sources are supported", name, binaryLabel)
		}
	}
	if gnSource == "" {
		if strings.HasPrefix(binaryLabel, ":") {
			binTarget := strings.TrimPrefix(binaryLabel, ":")
			if gnOut, ok := gnBins[binTarget]; ok {
				gnSource = "$root_out_dir/" + gnOut.outFile
			} else {
				gnSource = "$root_out_dir/" + binTarget
			}
		} else if _, target, ok := strings.Cut(binaryLabel, ":"); ok && target != "" {
			gnSource = "$root_out_dir/" + target
		} else {
			gnSource = "$root_out_dir/" + path.Base(binaryLabel)
		}
	}

	binaryList, err := scalarToListExpr(binaryArg)
	if err != nil {
		return fmt.Errorf("icu_renamed_binary %q binary: %v", name, err)
	}

	newArgs := []syntax.Expr{attrExpr("name", stringLiteral(name))}
	if testonlyArg != nil {
		newArgs = append(newArgs, testonlyArg)
	}
	newArgs = append(newArgs,
		attrExpr("source", stringLiteral(gnSource)),
		attrExpr("icu_source_deps", binaryList),
		destArg,
	)
	newArgs = append(newArgs, trailingArgs...)
	call.Args = newArgs
	return nil
}

// checkCompiledManifestConsumers fails if an un-skipped `fx_component()` uses an
// `fx_compiled_manifest()` in the same file as its `compiled_manifest`, because
// GN `fuchsia_component()` relies on `fuchsia_component_manifest()` to add the
// compiled manifest to the package, which GN `cm()` doesn't do.
func checkCompiledManifestConsumers(f *syntax.File) error {
	compiledManifests := map[string]bool{}
	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		if fn, ok := call.Fn.(*syntax.Ident); ok && fn.Name == "fx_compiled_manifest" {
			if name, ok := callStringAttr(call, "name"); ok {
				compiledManifests[name] = true
			}
		}
	}
	if len(compiledManifests) == 0 {
		return nil
	}
	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok || !isConvertedFxComponentRule(fn.Name) {
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}
		if skip {
			continue
		}
		cmVal, attrSkip, ok := callLocalLabelAttr(call, "compiled_manifest")
		if !ok || attrSkip || !compiledManifests[strings.TrimPrefix(cmVal, ":")] {
			continue
		}
		compName, _ := callStringAttr(call, "name")
		return stmtError(stmt, fmt.Errorf("fx_component %q compiled_manifest %q refers to an fx_compiled_manifest(), which isn't packaged in GN; use fx_component_manifest() instead", compName, cmVal))
	}
	return nil
}

// skipBazelOnlyComponentManifests omits any un-skipped `fx_component_manifest`
// or `fx_component_manifest_with_expectations` statement referenced via
// `compiled_manifest` by an unconverted test component or a skipped component
// in the same file and not by any un-skipped converted component,
// `fuchsia_structured_config_rust_lib`, or `fuchsia_structured_config_cpp_elf_lib`.
// It returns an error if such a manifest also has a redundant `# @bazel2gn:skip`.
func skipBazelOnlyComponentManifests(f *syntax.File) error {
	convertedConsumers := map[string]bool{}
	bazelOnlyConsumers := map[string]bool{}

	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok {
			continue
		}
		var cmAttr string
		switch fn.Name {
		case "fx_component", "icu_fuchsia_component",
			"fx_test_component", internalFxTestComponentRule,
			"fx_test_component_with_expectations", internalFxTestComponentWithExpectationsRule:
			cmAttr = "compiled_manifest"
		case "fuchsia_structured_config_rust_lib", "fuchsia_structured_config_cpp_elf_lib", "driver_component", "deprecated_do_not_use_legacy_dfv1_driver_component":
			cmAttr = "cm_label"
		default:
			continue
		}
		stmtSkip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}
		cmVal, attrSkip, ok := callLocalLabelAttr(call, cmAttr)
		if !ok {
			continue
		}
		mName := strings.TrimPrefix(cmVal, ":")
		if bazelRuleToGNTemplate[fn.Name] == noGNEquivalent || stmtSkip || attrSkip {
			bazelOnlyConsumers[mName] = true
		} else {
			convertedConsumers[mName] = true
		}
	}

	if len(bazelOnlyConsumers) == 0 {
		return nil
	}

	newStmts := make([]syntax.Stmt, 0, len(f.Stmts))
	for _, stmt := range f.Stmts {
		if call, ok := callOfStmt(stmt); ok {
			if fn, ok := call.Fn.(*syntax.Ident); ok &&
				(fn.Name == "fx_component_manifest" || fn.Name == "fx_component_manifest_with_expectations") {
				skip, err := hasSkipAnnotation(stmt)
				if err != nil {
					return err
				}
				if !hasRawAttributeAnnotation(stmt) {
					if name, ok := callStringAttr(call, "name"); ok && bazelOnlyConsumers[name] && !convertedConsumers[name] {
						if skip {
							return stmtError(stmt, fmt.Errorf("redundant `# @bazel2gn:skip` on %s %q: bazel2gn automatically omits manifests referenced only by Bazel-only or skipped components", fn.Name, name))
						}
						continue
					}
				}
			}
		}
		newStmts = append(newStmts, stmt)
	}
	f.Stmts = newStmts
	return nil
}

func callLocalLabelAttr(call *syntax.CallExpr, attr string) (val string, attrSkipped bool, ok bool) {
	for _, arg := range call.Args {
		if name, hasName := attrName(arg); hasName && name == attr {
			skip, err := hasSkipAnnotation(arg)
			if err != nil {
				return "", false, false
			}
			v, err := localTargetLabelValue(arg.(*syntax.BinaryExpr).Y)
			if err != nil || !strings.HasPrefix(v, ":") {
				return "", false, false
			}
			return v, skip, true
		}
	}
	return "", false, false
}

// hoistComponentManifests ensures that every un-skipped `fx_component_manifest`
// or `dml_outputs` appears before the first un-skipped target in the same file
// that calls GN `get_target_outputs()` on it (or on `${dml_label}_manifest`).
func hoistComponentManifests(f *syntax.File) error {
	manifestIdx := map[string]int{}
	for idx, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok || (!isFxManifestRule(fn.Name) && fn.Name != "dml_outputs") {
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}
		if skip {
			continue
		}
		if name, ok := callStringAttr(call, "name"); ok && name != "" {
			if fn.Name == "dml_outputs" {
				manifestIdx[name+"_manifest"] = idx
			} else {
				manifestIdx[name] = idx
			}
		}
	}
	if len(manifestIdx) == 0 {
		return nil
	}

	earliestConsumer := map[string]int{}
	for idx, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok {
			continue
		}
		var cmAttr string
		var isDMLLabel bool
		switch {
		case isConvertedFxComponentRule(fn.Name) || fn.Name == "icu_fuchsia_component":
			cmAttr = "compiled_manifest"
		case fn.Name == "fuchsia_structured_config_rust_lib" || fn.Name == "fuchsia_structured_config_cpp_elf_lib":
			cmAttr = "cm_label"
		case fn.Name == "driver_component" || fn.Name == "deprecated_do_not_use_legacy_dfv1_driver_component":
			cmAttr = "cm_label"
			if _, ok := unskippedCallStringAttr(call, "dml"); ok {
				cmAttr = "dml"
				isDMLLabel = true
			}
		case fn.Name == "driver_bind_bytecode" || fn.Name == "dml_parser_cc_library" || fn.Name == "dml_parser_rust_library":
			cmAttr = "dml"
			isDMLLabel = true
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
		cmVal, ok := unskippedCallStringAttr(call, cmAttr)
		if !ok || !strings.HasPrefix(cmVal, ":") {
			continue
		}
		mName := strings.TrimPrefix(cmVal, ":")
		if isDMLLabel {
			mName += "_manifest"
		}
		if _, exists := manifestIdx[mName]; !exists {
			continue
		}
		if prev, seen := earliestConsumer[mName]; !seen || idx < prev {
			earliestConsumer[mName] = idx
		}
	}

	hoistBefore := map[int][]syntax.Stmt{}
	hoisted := map[int]bool{}
	for idx, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok || (!isFxManifestRule(fn.Name) && fn.Name != "dml_outputs") {
			continue
		}
		name, ok := callStringAttr(call, "name")
		if !ok {
			continue
		}
		manifestName := name
		if fn.Name == "dml_outputs" {
			manifestName = name + "_manifest"
		}
		if consumerIdx, ok := earliestConsumer[manifestName]; ok && consumerIdx < idx {
			hoistBefore[consumerIdx] = append(hoistBefore[consumerIdx], stmt)
			hoisted[idx] = true
		}
	}
	if len(hoisted) == 0 {
		return nil
	}

	newStmts := make([]syntax.Stmt, 0, len(f.Stmts))
	for idx, stmt := range f.Stmts {
		if before := hoistBefore[idx]; len(before) > 0 {
			newStmts = append(newStmts, before...)
		}
		if !hoisted[idx] {
			newStmts = append(newStmts, stmt)
		}
	}
	f.Stmts = newStmts
	return nil
}

type gnBinaryOutput struct {
	// outFile is the output filename produced in `$root_out_dir` (for targets
	// built directly in `$root_out_dir`).
	outFile string
	// defaultDest is the default package installation path emitted by the GN
	// target's `distribution_entries` metadata (e.g. `"bin/<output_name>"` or
	// `"lib/lib<output_name>.so"`).
	defaultDest string
	// ruleName is the Bazel rule name defining this target.
	ruleName string
	// allowRenamed reports whether a non-default `fx_packaged_binary`
	// destination can be emitted as a GN `renamed_binary()` reading
	// `"$root_out_dir/" + outFile` (and whether `linux_resource` can pass
	// `bin_output_name`). C++ `shared_library()` targets
	// (`fx_cc_shared_library` and `fuchsia_cc_dso`) redirect to
	// `$shlib_toolchain`, so they cannot use a `$root_out_dir`
	// `renamed_binary()`.
	allowRenamed bool
	// disallowPackagedRename rejects non-default `fx_packaged_binary`
	// destinations on rules (such as C++ `loadable_module` targets converted
	// from `cc_binary` / `fx_cc_binary` with `linkshared = True`) that redirect
	// to `$shlib_toolchain` in Fuchsia packages while still allowing
	// `linux_resource` to inspect `outFile` in Linux toolchains.
	disallowPackagedRename bool
}

// indexGNBinaries maps each un-skipped binary or shared-object target name
// defined in `f` to the output filename and default distribution destination
// produced by its converted GN target.
func indexGNBinaries(f *syntax.File) (map[string]gnBinaryOutput, error) {
	return indexGNBinariesWithConfig(f, nil)
}

func indexGNBinariesWithConfig(f *syntax.File, cfg *Config) (map[string]gnBinaryOutput, error) {
	outputs := map[string]gnBinaryOutput{}
	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok || cfg.isNoGNEquivalent(fn.Name) {
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return nil, err
		}
		if skip {
			continue
		}
		name, ok := callStringAttr(call, "name")
		if !ok || name == "" {
			continue
		}

		rawOut, hasRawOut := rawOutputNameFromStmt(stmt, call)
		// `gn_output_name` on `fx_cc_binary`, `fx_cc_test_binary`, `vulkan_executable`, and `vulkan_test` sets the GN `output_name`.
		if fn.Name == "fx_cc_binary" || fn.Name == "fx_cc_test_binary" || fn.Name == "vulkan_executable" || fn.Name == "vulkan_test" {
			if out, ok := unskippedCallStringAttr(call, "gn_output_name"); ok && out != "" {
				rawOut, hasRawOut = out, true
			}
		}
		// `output_name` on `icu_executable` and `icu_rustc_binary` is the only naming
		// attribute, and maps directly to GN `output_name`.
		if fn.Name == "icu_executable" || fn.Name == "icu_rustc_binary" {
			if out, ok := unskippedCallStringAttr(call, "output_name"); ok && out != "" {
				rawOut, hasRawOut = out, true
			}
		}

		switch fn.Name {
		case "cc_binary", "fx_cc_binary", "fx_cc_test_binary", "icu_executable", "vulkan_executable", "vulkan_test":
			// GN `executable()` and `cc_test_executable()` (which
			// `fx_cc_test_binary()` becomes) both install to `"bin/"`, while
			// `linkshared = True` on `cc_binary()` / `fx_cc_binary()` converts to
			// GN `loadable_module()`, which installs to `"lib/"` and redirects to
			// `$shlib_toolchain` on Fuchsia.
			outName := name
			if hasRawOut {
				outName = rawOut
			}
			defaultDest := "bin/" + outName
			isLoadableModule := (fn.Name == "cc_binary" || fn.Name == "fx_cc_binary") && unskippedCallBoolTrue(call, "linkshared")
			if isLoadableModule {
				outName = strings.TrimSuffix(outName, ".so") + ".so"
				defaultDest = "lib/" + outName
			}
			outputs[name] = gnBinaryOutput{
				outFile:                outName,
				defaultDest:            defaultDest,
				ruleName:               fn.Name,
				allowRenamed:           true,
				disallowPackagedRename: isLoadableModule,
			}
		case "cc_binary_host_tool", "idk_cc_binary_host_tool",
			"go_binary", "go_binary_host_tool", "idk_go_binary_host_tool":
			outName := name
			if hasRawOut {
				outName = rawOut
			}
			outputs[name] = gnBinaryOutput{
				outFile:      outName,
				defaultDest:  "bin/" + outName,
				ruleName:     fn.Name,
				allowRenamed: true,
			}
		case "rustc_binary", "rust_binary", "rustc_binary_host_tool", "idk_rustc_binary_host_tool", "icu_rustc_binary":
			outName := name
			// `icu_rustc_binary` is named only by `output_name` (see `rawOut` above).
			if fn.Name != "icu_rustc_binary" {
				if bn, ok := unskippedCallStringAttr(call, "binary_name"); ok {
					outName = bn
				} else if cn, ok := unskippedCallStringAttr(call, "crate_name"); ok {
					outName = cn
				}
			}
			if hasRawOut {
				outName = rawOut
			}
			outputs[name] = gnBinaryOutput{
				outFile:      outName,
				defaultDest:  "bin/" + outName,
				ruleName:     fn.Name,
				allowRenamed: true,
			}
			if unskippedCallBoolTrue(call, "with_unit_tests") {
				testOut := strings.ReplaceAll(outName+"_bin_test", "-", "_")
				outputs[name+"_test"] = gnBinaryOutput{
					outFile:      testOut,
					defaultDest:  "bin/" + testOut,
					ruleName:     fn.Name,
					allowRenamed: true,
				}
			}
		case "rustc_test":
			outName := name
			if bn, ok := unskippedCallStringAttr(call, "binary_name"); ok {
				outName = bn
			} else if cn, ok := unskippedCallStringAttr(call, "crate_name"); ok {
				outName = cn
			}
			if hasRawOut {
				outName = rawOut
			}
			testOut := strings.ReplaceAll(outName, "-", "_")
			outputs[name] = gnBinaryOutput{
				outFile:      testOut,
				defaultDest:  "bin/" + testOut,
				ruleName:     fn.Name,
				allowRenamed: true,
			}
		case "rustc_library", "rust_library":
			if unskippedCallBoolTrue(call, "with_unit_tests") {
				crateName := name
				if cn, ok := unskippedCallStringAttr(call, "crate_name"); ok {
					crateName = cn
				}
				testOut := strings.ReplaceAll(crateName, "-", "_") + "_lib_test"
				outputs[name+"_test"] = gnBinaryOutput{
					outFile:      testOut,
					defaultDest:  "bin/" + testOut,
					ruleName:     fn.Name,
					allowRenamed: true,
				}
			}
		case "fx_cc_shared_library", "fx_cc_shared_library_zx":
			soFile := fxCcSharedLibraryFileName(name, call, rawOut, hasRawOut)
			outputs[name] = gnBinaryOutput{
				outFile:      soFile,
				defaultDest:  "lib/" + soFile,
				ruleName:     fn.Name,
				allowRenamed: false,
			}
		case "fuchsia_cc_dso":
			outName := name
			if on, ok := unskippedCallStringAttr(call, "output_name"); ok && on != "" {
				outName = on
			}
			if hasRawOut {
				outName = rawOut
			}
			soFile := "lib" + outName + ".so"
			outputs[name] = gnBinaryOutput{
				outFile:      soFile,
				defaultDest:  "lib/" + soFile,
				ruleName:     fn.Name,
				allowRenamed: false,
			}
		case "rustc_cdylib", "fuchsia_rust_dso":
			outName := name
			if on, ok := unskippedCallStringAttr(call, "output_name"); ok && on != "" {
				outName = on
			} else if cn, ok := unskippedCallStringAttr(call, "crate_name"); ok && cn != "" {
				outName = strings.ReplaceAll(cn, "-", "_")
			}
			if hasRawOut {
				outName = rawOut
			}
			soFile := "lib" + outName + ".so"
			outputs[name] = gnBinaryOutput{
				outFile:      soFile,
				defaultDest:  "lib/" + soFile,
				ruleName:     fn.Name,
				allowRenamed: true,
			}
		}
	}
	return outputs, nil
}

func rawOutputNameFromStmt(stmt syntax.Stmt, call *syntax.CallExpr) (string, bool) {
	start, _ := call.Span()
	rawAttrs, err := rawAttributesFromComments(start.Line, stmt.Comments(), call.Comments())
	if err != nil {
		return "", false
	}
	for _, raw := range rawAttrs {
		if m := rawOutputNameRE.FindStringSubmatch(raw); m != nil {
			return m[1], true
		}
	}
	return "", false
}

func unskippedCallStringAttr(call *syntax.CallExpr, attr string) (string, bool) {
	for _, arg := range call.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			continue
		}
		if name, ok := attrName(arg); ok && name == attr {
			val, err := stringLiteralValue(arg.(*syntax.BinaryExpr).Y)
			return val, err == nil
		}
	}
	return "", false
}

func unskippedCallBoolTrue(call *syntax.CallExpr, attr string) bool {
	for _, arg := range call.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			continue
		}
		if name, ok := attrName(arg); ok && name == attr {
			ident, ok := unwrapParenExpr(arg.(*syntax.BinaryExpr).Y).(*syntax.Ident)
			return ok && ident.Name == "True"
		}
	}
	return false
}

func resolveComponentDepsExpr(
	expr syntax.Expr,
	compName string,
	pkgBins map[string]*packagedBinaryRecord,
	gnBins map[string]gnBinaryOutput,
	varStmts map[string]*syntax.AssignStmt,
	visitedVars map[string]bool,
) (syntax.Expr, error) {
	switch v := expr.(type) {
	case *syntax.ParenExpr:
		inner, err := resolveComponentDepsExpr(v.X, compName, pkgBins, gnBins, varStmts, visitedVars)
		if err != nil {
			return nil, err
		}
		v.X = inner
		return v, nil
	case *syntax.ListExpr:
		for i, elem := range v.List {
			skip, err := hasSkipAnnotation(elem)
			if err != nil {
				return nil, err
			}
			if skip {
				continue
			}
			rewritten, err := resolveComponentDepsExpr(elem, compName, pkgBins, gnBins, varStmts, visitedVars)
			if err != nil {
				return nil, err
			}
			v.List[i] = rewritten
		}
		return v, nil
	case *syntax.BinaryExpr:
		if v.Op == syntax.PLUS {
			lhs, err := resolveComponentDepsExpr(v.X, compName, pkgBins, gnBins, varStmts, visitedVars)
			if err != nil {
				return nil, err
			}
			rhs, err := resolveComponentDepsExpr(v.Y, compName, pkgBins, gnBins, varStmts, visitedVars)
			if err != nil {
				return nil, err
			}
			v.X = lhs
			v.Y = rhs
		}
		return v, nil
	case *syntax.CondExpr:
		tBranch, err := resolveComponentDepsExpr(v.True, compName, pkgBins, gnBins, varStmts, visitedVars)
		if err != nil {
			return nil, err
		}
		fBranch, err := resolveComponentDepsExpr(v.False, compName, pkgBins, gnBins, varStmts, visitedVars)
		if err != nil {
			return nil, err
		}
		v.True = tBranch
		v.False = fBranch
		return v, nil
	case *syntax.CallExpr:
		if isSelectCall(v) && len(v.Args) == 1 {
			if dict, ok := unwrapParenExpr(v.Args[0]).(*syntax.DictExpr); ok {
				for _, entry := range dict.List {
					kv, ok := entry.(*syntax.DictEntry)
					if !ok {
						continue
					}
					rewritten, err := resolveComponentDepsExpr(kv.Value, compName, pkgBins, gnBins, varStmts, visitedVars)
					if err != nil {
						return nil, err
					}
					kv.Value = rewritten
				}
			}
		}
		return v, nil
	case *syntax.Ident:
		if assign, ok := varStmts[v.Name]; ok && !visitedVars[v.Name] {
			visitedVars[v.Name] = true
			rewritten, err := resolveComponentDepsExpr(assign.RHS, compName, pkgBins, gnBins, varStmts, visitedVars)
			if err != nil {
				return nil, err
			}
			assign.RHS = rewritten
		}
		return v, nil
	case *syntax.Literal:
		if _, hasOverwrite := overwrittenPath(v); hasOverwrite {
			return v, nil
		}
		label, ok := v.Value.(string)
		if !ok || !strings.HasPrefix(label, ":") {
			return v, nil
		}
		targetName := strings.TrimPrefix(label, ":")
		rec, isPkgBin := pkgBins[targetName]
		if !isPkgBin {
			return v, nil
		}
		resolvedLabel, err := resolvePackagedBinaryRecord(rec, targetName, compName, gnBins)
		if err != nil {
			return nil, err
		}
		if resolvedLabel == label {
			return v, nil
		}
		rewritten := *v
		rewritten.Value = resolvedLabel
		rewritten.Raw = gnQuote(resolvedLabel)
		return &rewritten, nil
	default:
		return expr, nil
	}
}

func resolvePackagedBinaryRecord(
	rec *packagedBinaryRecord,
	pkgBinName string,
	compName string,
	gnBins map[string]gnBinaryOutput,
) (string, error) {
	if rec.emittedName {
		return ":" + pkgBinName, nil
	}

	var binaryLabel, binaryName string
	installRoot := "bin/"
	var testonlyArg *syntax.BinaryExpr
	var trailingArgs []syntax.Expr

	for _, arg := range rec.call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return "", fmt.Errorf("fx_packaged_binary %q only accepts keyword arguments, got %T", pkgBinName, arg)
		}
		shouldSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return "", fmt.Errorf("failed to check skip annotation: %v", err)
		}
		if shouldSkip {
			continue
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return "", fmt.Errorf("expected identifier for argument name in fx_packaged_binary %q, got %T", pkgBinName, binaryExpr.X)
		}
		if !allowedFxPackagedBinaryAttrs[ident.Name] {
			return "", fmt.Errorf("bazel2gn doesn't support attribute %q of fx_packaged_binary %q; use # @bazel2gn:skip on fx_component %q and write the GN copy by hand", ident.Name, pkgBinName, compName)
		}
		switch ident.Name {
		case "name":
			// Handled via pkgBinName.
		case "binary":
			binaryLabel, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return "", fmt.Errorf("fx_packaged_binary %q binary: %v", pkgBinName, err)
			}
		case "binary_name":
			binaryName, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return "", fmt.Errorf("fx_packaged_binary %q binary_name: %v", pkgBinName, err)
			}
		case "install_root":
			installRoot, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return "", fmt.Errorf("fx_packaged_binary %q install_root: %v", pkgBinName, err)
			}
		case "testonly":
			testonlyArg = binaryExpr
		case "visibility", "target_compatible_with":
			trailingArgs = append(trailingArgs, binaryExpr)
		case "tags":
			// Bazel tags on fx_packaged_binary (e.g. "manual") have no GN meaning.
		}
	}

	if binaryLabel == "" {
		return "", fmt.Errorf("missing `binary` attribute in fx_packaged_binary %q", pkgBinName)
	}
	if binaryName == "" {
		return "", fmt.Errorf("missing `binary_name` attribute in fx_packaged_binary %q", pkgBinName)
	}
	if !strings.HasPrefix(binaryLabel, ":") {
		return "", fmt.Errorf("fx_packaged_binary %q binary %q (used by fx_component %q) must be a target in the same BUILD.bazel (\":<bin>\"); use # @bazel2gn:skip on fx_component %q and write the GN copy by hand", pkgBinName, binaryLabel, compName, compName)
	}

	binTarget := strings.TrimPrefix(binaryLabel, ":")
	gnOut, ok := gnBins[binTarget]
	if !ok {
		return "", fmt.Errorf("fx_packaged_binary %q binary %q (used by fx_component %q) does not refer to an unskipped binary target in the same BUILD.bazel; use # @bazel2gn:skip on fx_component %q and write the GN copy by hand", pkgBinName, binaryLabel, compName, compName)
	}

	dest := installRoot + binaryName
	if dest == gnOut.defaultDest {
		return ":" + binTarget, nil
	}
	if !gnOut.allowRenamed || gnOut.disallowPackagedRename {
		return "", fmt.Errorf("fx_packaged_binary %q (wrapping %s %q, used by fx_component %q) installs to %q, but GN %s only supports its default destination %q (set install_root = \"lib/\" and binary_name = %q)", pkgBinName, gnOut.ruleName, binaryLabel, compName, dest, gnOut.ruleName, gnOut.defaultDest, gnOut.outFile)
	}

	if rec.skipped {
		return "", fmt.Errorf("fx_packaged_binary %q is referenced by fx_component %q and requires a GN renamed_binary target (dest %q != default %q), so it cannot have # @bazel2gn:skip", pkgBinName, compName, dest, gnOut.defaultDest)
	}
	if hasRawAttributeAnnotation(rec.stmt) {
		return "", errors.New("raw_attribute annotation is not supported on fx_packaged_binary")
	}

	newArgs := []syntax.Expr{attrExpr("name", stringLiteral(pkgBinName))}
	if testonlyArg != nil {
		newArgs = append(newArgs, testonlyArg)
	}
	newArgs = append(newArgs,
		attrExpr("source", stringLiteral("$root_out_dir/"+gnOut.outFile)),
		attrExpr("source_deps", &syntax.ListExpr{List: []syntax.Expr{stringLiteral(":" + binTarget)}}),
		attrExpr("dest", stringLiteral(dest)),
	)
	newArgs = append(newArgs, trailingArgs...)
	rec.call.Fn = &syntax.Ident{Name: internalRenamedBinaryRule}
	rec.call.Args = newArgs
	rec.emittedName = true
	return ":" + pkgBinName, nil
}

// mergeDepExprsToGN converts one or two dep-list attribute assignments to a single GN attribute.
func mergeDepExprsToGN(gnName string, first, second *syntax.BinaryExpr) ([]string, error) {
	if first == nil && second == nil {
		return nil, nil
	}
	var expr syntax.Expr
	if first != nil && second != nil {
		l1, ok1 := unwrapParenExpr(first.Y).(*syntax.ListExpr)
		l2, ok2 := unwrapParenExpr(second.Y).(*syntax.ListExpr)
		if ok1 && ok2 {
			combined := make([]syntax.Expr, 0, len(l1.List)+len(l2.List))
			combined = append(combined, l1.List...)
			combined = append(combined, l2.List...)
			expr = &syntax.ListExpr{List: combined}
		} else {
			var lines []string
			part1, err := exprToGN(first.Y, []transformer{bazelDepToGN})
			if err != nil {
				return nil, err
			}
			part1[0] = gnName + " = " + part1[0]
			lines = append(lines, part1...)
			part2, err := exprToGN(second.Y, []transformer{bazelDepToGN})
			if err != nil {
				return nil, err
			}
			part2[0] = gnName + " += " + part2[0]
			lines = append(lines, part2...)
			return lines, nil
		}
	} else if first != nil {
		expr = first.Y
	} else {
		expr = second.Y
	}
	lines, err := exprToGN(expr, []transformer{bazelDepToGN})
	if err != nil {
		return nil, err
	}
	lines[0] = gnName + " = " + lines[0]
	return lines, nil
}

// icuFuchsiaPackageToGN converts an `icu_fuchsia_package()` target to GN.
func icuFuchsiaPackageToGN(call *syntax.CallExpr) ([]string, error) {
	var name, packageName string
	var components, resources, icuComponents, icuResources, subpackages, renamedSubpackages, testonly, visArg *syntax.BinaryExpr
	var validateElfBinaries, validateStructuredConfig *syntax.BinaryExpr
	var wrappingConditions []string

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return nil, fmt.Errorf("icu_fuchsia_package only accepts keyword arguments, got %T", arg)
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
			return nil, fmt.Errorf("expected identifier for argument name in icu_fuchsia_package, got %T", binaryExpr.X)
		}

		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("icu_fuchsia_package name: %v", err)
			}
		case "package_name":
			packageName, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("icu_fuchsia_package package_name: %v", err)
			}
		case "components":
			components = binaryExpr
		case "resources":
			resources = binaryExpr
		case "icu_components":
			icuComponents = binaryExpr
		case "icu_resources":
			icuResources = binaryExpr
		case "subpackages":
			subpackages = binaryExpr
		case "renamed_subpackages":
			renamedSubpackages = binaryExpr
		case "validate_elf_binaries":
			validateElfBinaries = binaryExpr
		case "validate_structured_config":
			validateStructuredConfig = binaryExpr
		case "testonly":
			testonly = binaryExpr
		case "visibility":
			visArg = binaryExpr
		case "target_compatible_with":
			wrappingConditions, err = targetCompatibleWithToGNConditions(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("converting target_compatible_with of icu_fuchsia_package: %v", err)
			}
		default:
			return nil, fmt.Errorf("bazel2gn does not support attribute %q of icu_fuchsia_package", ident.Name)
		}
	}

	if name == "" {
		return nil, errors.New("missing `name` attribute in icu_fuchsia_package")
	}

	var body []string
	if packageName != "" {
		body = append(body, fmt.Sprintf("package_name = %s", strconv.Quote(packageName)))
	}
	for _, pair := range []struct {
		gnName string
		first  *syntax.BinaryExpr
		second *syntax.BinaryExpr
	}{
		{"icu_deps", icuComponents, icuResources},
		{"deps", components, resources},
		{"subpackages", subpackages, nil},
	} {
		lines, err := mergeDepExprsToGN(pair.gnName, pair.first, pair.second)
		if err != nil {
			return nil, fmt.Errorf("converting icu_fuchsia_package %q %s: %v", name, pair.gnName, err)
		}
		body = append(body, lines...)
	}
	if renamedSubpackages != nil {
		lines, err := renamedSubpackagesToGN(renamedSubpackages.Y)
		if err != nil {
			return nil, fmt.Errorf("converting icu_fuchsia_package %q renamed_subpackages: %v", name, err)
		}
		body = append(body, lines...)
	}

	if validateElfBinaries != nil {
		rhs, ok := unwrapParenExpr(validateElfBinaries.Y).(*syntax.Ident)
		if !ok || (rhs.Name != "True" && rhs.Name != "False") {
			return nil, fmt.Errorf("icu_fuchsia_package %q validate_elf_binaries must be True or False", name)
		}
		body = append(body, fmt.Sprintf("disable_elf_binaries_checks = %t", rhs.Name == "False"))
	}
	if validateStructuredConfig != nil {
		rhs, ok := unwrapParenExpr(validateStructuredConfig.Y).(*syntax.Ident)
		if !ok || (rhs.Name != "True" && rhs.Name != "False") {
			return nil, fmt.Errorf("icu_fuchsia_package %q validate_structured_config must be True or False", name)
		}
		body = append(body, fmt.Sprintf("validate_structured_config = %t", rhs.Name == "True"))
	}
	if testonly != nil {
		lines, err := exprToGN(testonly.Y, nil)
		if err != nil {
			return nil, fmt.Errorf("converting icu_fuchsia_package %q testonly: %v", name, err)
		}
		lines[0] = "testonly = " + lines[0]
		body = append(body, lines...)
	}
	if visArg != nil {
		lines, err := exprToGN(visArg.Y, []transformer{bazelVisibilityToGN})
		if err != nil {
			return nil, fmt.Errorf("converting icu_fuchsia_package %q visibility: %v", name, err)
		}
		lines[0] = "visibility = " + lines[0]
		body = append(body, lines...)
	}

	ret := []string{fmt.Sprintf("icu_fuchsia_package(%q) {", name)}
	ret = append(ret, indent(body, 1)...)
	ret = append(ret, "}")
	if len(wrappingConditions) > 0 {
		ret = append([]string{
			fmt.Sprintf("if (%s) {", strings.Join(wrappingConditions, " && ")),
		}, indent(ret, 1)...)
		ret = append(ret, "}")
	}
	return ret, nil
}
