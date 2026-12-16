// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"errors"
	"fmt"
	"strconv"
	"strings"

	"go.starlark.net/syntax"
)

var allowedFuzzerComponentAttrs = map[string]bool{
	"name":                   true,
	"manifest":               true,
	"component_name":         true,
	"includes":               true,
	"restricted_features":    true,
	"check_includes":         true,
	"test_type":              true,
	"deps":                   true,
	"testonly":               true,
	"visibility":             true,
	"tags":                   true,
	"target_compatible_with": true,
}

// validateFuzzerComponent validates a Bazel `fuzzer_component()` call before
// converting it to GN `fuchsia_fuzzer_component()`.
func validateFuzzerComponent(call *syntax.CallExpr) error {
	var name string
	hasManifest := false

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return fmt.Errorf("fuzzer_component only accepts keyword arguments, got %T", arg)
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
		if !allowedFuzzerComponentAttrs[ident.Name] {
			return fmt.Errorf("bazel2gn doesn't support attribute %q of fuzzer_component; use # @bazel2gn:skip and write the GN copy by hand", ident.Name)
		}
		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return fmt.Errorf("fuzzer_component name: %v", err)
			}
		case "manifest":
			hasManifest = true
		case "testonly":
			if rhsIdent, ok := unwrapParenExpr(binaryExpr.Y).(*syntax.Ident); !ok || rhsIdent.Name != "True" {
				return errors.New("fuzzer_component targets are always testonly; testonly must be True if specified")
			}
		}
	}

	if name == "" {
		return errors.New("missing `name` attribute in fuzzer_component")
	}
	if !hasManifest {
		return fmt.Errorf("missing `manifest` attribute in fuzzer_component %q", name)
	}
	return nil
}

func unskippedListExpr(expr syntax.Expr, rule, attr string) (*syntax.ListExpr, error) {
	listExpr, ok := unwrapParenExpr(expr).(*syntax.ListExpr)
	if !ok {
		return nil, fmt.Errorf("expected list literal for %s %s, got %T", rule, attr, expr)
	}
	var unskipped []syntax.Expr
	for _, elm := range listExpr.List {
		shouldSkip, err := hasSkipAnnotation(elm)
		if err != nil {
			return nil, fmt.Errorf("failed to check skip annotation: %v", err)
		}
		if !shouldSkip {
			unskipped = append(unskipped, elm)
		}
	}
	if len(unskipped) == 0 {
		return nil, nil
	}
	return &syntax.ListExpr{List: unskipped}, nil
}

// fuzzerPackageToGN converts a Bazel `fuzzer_package()` macro call to a GN
// `fuchsia_fuzzer_package()` target.
//
// Like `fx_unittest_package()` and `fx_package()` with `test_components`, the
// GN package name gets a `-gn` suffix so both copies can be published to the
// same package repository during dual-build migration. `package_target_name`
// is set from the unsuffixed package name (`<package_name>_package`) so the
// underlying `fuchsia_package()` target label continues to match
// `//build/fuzzing/fuzzer_packages.gni`.
func fuzzerPackageToGN(call *syntax.CallExpr) ([]string, error) {
	var name, packageName string
	var cppComponents, rustComponents *syntax.ListExpr
	var components, resources, subpackages, visArg *syntax.BinaryExpr
	var validateElfBinaries, validateStructuredConfig *syntax.BinaryExpr
	var wrappingConditions []string

	const skipHint = "use # @bazel2gn:skip and write the GN copy by hand"
	specBuilder := newFxTestSpecBuilder()

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return nil, fmt.Errorf("fuzzer_package only accepts keyword arguments, got %T", arg)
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
		if handled, err := specBuilder.handleAttr(ident.Name, binaryExpr.Y, "fuzzer_package", skipHint); handled {
			if err != nil {
				return nil, err
			}
			continue
		}

		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("fuzzer_package name: %v", err)
			}
		case "package_name":
			packageName, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("fuzzer_package package_name: %v", err)
			}
		case "cpp_fuzzer_components":
			cppComponents, err = unskippedListExpr(binaryExpr.Y, "fuzzer_package", "cpp_fuzzer_components")
			if err != nil {
				return nil, err
			}
		case "rust_fuzzer_components":
			rustComponents, err = unskippedListExpr(binaryExpr.Y, "fuzzer_package", "rust_fuzzer_components")
			if err != nil {
				return nil, err
			}
		case "components":
			components = binaryExpr
		case "resources":
			resources = binaryExpr
		case "subpackages":
			subpackages = binaryExpr
		case "validate_elf_binaries":
			validateElfBinaries = binaryExpr
		case "validate_structured_config":
			validateStructuredConfig = binaryExpr
		case "testonly":
			if rhsIdent, ok := unwrapParenExpr(binaryExpr.Y).(*syntax.Ident); !ok || rhsIdent.Name != "True" {
				return nil, errors.New("fuzzer_package targets are always testonly; testonly must be True if specified")
			}
		case "visibility":
			visArg = binaryExpr
		case "target_compatible_with":
			wrappingConditions, err = targetCompatibleWithToGNConditions(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("converting Bazel target_compatible_with to GN conditions: %v", err)
			}
		case "tags":
			// Bazel tags on fuzzer packages have no GN meaning.
		default:
			return nil, fmt.Errorf("bazel2gn doesn't support attribute %q of fuzzer_package; %s", ident.Name, skipHint)
		}
	}

	if name == "" {
		return nil, errors.New("missing `name` attribute in fuzzer_package")
	}
	if cppComponents == nil && rustComponents == nil {
		return nil, fmt.Errorf("fuzzer_package %q must specify at least one component in cpp_fuzzer_components or rust_fuzzer_components", name)
	}
	if packageName == "" {
		packageName = name
	}

	body := []string{
		fmt.Sprintf("package_name = %s", strconv.Quote(packageName+gnTestPackageNameSuffix)),
		fmt.Sprintf("package_target_name = %s", strconv.Quote(packageName+"_package")),
	}

	for _, fuzzerList := range []struct {
		gnName string
		expr   *syntax.ListExpr
	}{
		{"cpp_fuzzer_components", cppComponents},
		{"rust_fuzzer_components", rustComponents},
	} {
		if fuzzerList.expr == nil {
			continue
		}
		lines, err := exprToGN(fuzzerList.expr, []transformer{bazelDepToGN})
		if err != nil {
			return nil, fmt.Errorf("converting fuzzer_package %q %s: %v", name, fuzzerList.gnName, err)
		}
		lines[0] = fuzzerList.gnName + " = " + lines[0]
		body = append(body, lines...)
	}

	depsLines, err := mergeDepExprsToGN("deps", components, resources)
	if err != nil {
		return nil, fmt.Errorf("converting fuzzer_package %q deps: %v", name, err)
	}
	body = append(body, depsLines...)

	if subpackages != nil {
		lines, err := exprToGN(subpackages.Y, []transformer{bazelDepToGN})
		if err != nil {
			return nil, fmt.Errorf("converting fuzzer_package %q subpackages: %v", name, err)
		}
		lines[0] = "subpackages = " + lines[0]
		body = append(body, lines...)
	}

	if validateElfBinaries != nil {
		rhs, ok := unwrapParenExpr(validateElfBinaries.Y).(*syntax.Ident)
		if !ok || (rhs.Name != "True" && rhs.Name != "False") {
			return nil, fmt.Errorf("fuzzer_package %q validate_elf_binaries must be True or False; use # @bazel2gn:skip and write the GN copy by hand", name)
		}
		body = append(body, fmt.Sprintf("disable_elf_binaries_checks = %t", rhs.Name == "False"))
	}
	if validateStructuredConfig != nil {
		rhs, ok := unwrapParenExpr(validateStructuredConfig.Y).(*syntax.Ident)
		if !ok || (rhs.Name != "True" && rhs.Name != "False") {
			return nil, fmt.Errorf("fuzzer_package %q validate_structured_config must be True or False; use # @bazel2gn:skip and write the GN copy by hand", name)
		}
		body = append(body, fmt.Sprintf("validate_structured_config = %t", rhs.Name == "True"))
	}

	if testSpecs := specBuilder.toGN(); len(testSpecs) > 0 {
		body = append(body, testSpecs...)
	}

	if visArg != nil {
		lines, err := attrAssignmentToGN(visArg, "fuzzer_package", nil /*compiledActionOutputs*/, false /*appendDeps*/, false /*hasWithUnitTests*/)
		if err != nil {
			return nil, fmt.Errorf("converting fuzzer_package visibility: %v", err)
		}
		body = append(body, lines...)
	}

	ret := []string{fmt.Sprintf("fuchsia_fuzzer_package(%s) {", strconv.Quote(name))}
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
