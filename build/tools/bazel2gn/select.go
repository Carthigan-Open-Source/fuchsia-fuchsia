// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"fmt"
	"strings"

	"go.starlark.net/syntax"
)

// defaultBazelSelectCondition is the default match-the-rest select condition.
const defaultBazelSelectCondition = "//conditions:default"

const variantFeaturesTargetPrefix = "//build/bazel/config/variant_features:"

// bazelSelectConditionToGN maps from Bazel select conditions (the keys of the
// dictionaries to select calls) to GN condition expressions (the condition to
// check in if statements).
var bazelSelectConditionToGN = buildBazelSelectConditions()

func buildBazelSelectConditions() map[string]string {
	conds := map[string]string{
		"@platforms//os:fuchsia":                            "is_fuchsia",
		"@platforms//os:linux":                              "is_linux",
		"@platforms//cpu:x86_64":                            `current_cpu == "x64"`,
		"@platforms//cpu:arm":                               `current_cpu == "arm"`,
		"@platforms//cpu:armv7":                             `current_cpu == "arm"`,
		"@platforms//cpu:arm64":                             `current_cpu == "arm64"`,
		"@platforms//cpu:aarch64":                           `current_cpu == "arm64"`,
		"@platforms//cpu:riscv64":                           `current_cpu == "riscv64"`,
		"//build/bazel/platforms:linux_flavor_starnix":      "is_linux && !is_host",
		"//build/bazel/platforms:is_host_os":                "is_host",
		"//build/bazel/platforms:is_fuchsia_with_sdk_rules": "false", // GN build is always platform; branch is dropped.
		"//build/bazel/platforms:is_fuchsia_platform":       "is_fuchsia",
		"//build/bazel/platforms:is_fuchsia_x64":            `is_fuchsia && current_cpu == "x64"`,
		"//build/bazel/platforms:is_fuchsia_arm64":          `is_fuchsia && current_cpu == "arm64"`,
		"//build/bazel/platforms:is_fuchsia_riscv64":        `is_fuchsia && current_cpu == "riscv64"`,
		"//build/bazel/platforms:is_linux_x64":              `is_linux && current_cpu == "x64"`,
		"//build/bazel/platforms:is_linux_arm64":            `is_linux && current_cpu == "arm64"`,
	}

	set := func(key, val string) {
		if _, exists := conds[key]; exists {
			panic(fmt.Sprintf("duplicate Bazel select condition key %q", key))
		}
		conds[key] = val
	}

	registerBoolPkg := func(pkg, aliasName, trueExpr, falseExpr string) {
		for _, k := range []string{pkg + ":true", pkg + ":" + aliasName, pkg} {
			set(k, trueExpr)
		}
		set(pkg+":false", falseExpr)
	}

	registerVariantFeature := func(feature, trueExpr, falseExpr string) {
		set(variantFeaturesTargetPrefix+feature+"_true", trueExpr)
		set(variantFeaturesTargetPrefix+feature+"_false", falseExpr)
	}

	// Pure tag-based features in //build/bazel/config/variant_features/ (keep in
	// sync with //build/bazel/config/bazel_args.gni).
	for _, feature := range []string{
		"cfi",
		"fuzzer",
		"heapdump",
		"hwasan",
		"instrumented",
		"lsan",
		"lto",
		"msan",
		"sancov",
		"tsan",
		"ubsan",
	} {
		registerVariantFeature(
			feature,
			gnHasVariantTag(feature),
			gnLacksVariantTag(feature),
		)
	}

	// GN's hwasan variants also set `"asan"` in `toolchain_variant.tags`, so the
	// Bazel `asan` feature is enabled only when `"hwasan"` is absent.
	registerVariantFeature(
		"asan",
		gnHasVariantTag("asan")+" && "+gnLacksVariantTag("hwasan"),
		gnLacksVariantTag("asan")+" || "+gnHasVariantTag("hwasan"),
	)

	// Config-based features in //build/bazel/config/variant_features/.
	for _, entry := range []struct {
		feature string
		cfg     string
	}{
		{feature: "coverage-cts", cfg: "//build/config/profile:coverage-cts"},
		{feature: "profile", cfg: "//build/config/profile"},
		{feature: "profile-use", cfg: "//build/config/profile:profile-use"},
		{feature: "profile-use-rust", cfg: "//build/config/profile:profile-use-rust"},
		{feature: "thinlto", cfg: "//build/config/lto:thinlto"},
	} {
		registerVariantFeature(
			entry.feature,
			gnHasVariantConfig(entry.cfg),
			gnLacksVariantConfig(entry.cfg),
		)
	}

	// Disambiguated coverage and profile features in
	// //build/bazel/config/variant_features/.
	registerVariantFeature(
		"coverage",
		gnHasVariantTag("coverage_clang")+" && "+gnLacksVariantConfig("//build/config/profile:coverage-cts"),
		gnLacksVariantTag("coverage_clang")+" || "+gnHasVariantConfig("//build/config/profile:coverage-cts"),
	)
	registerVariantFeature(
		"coverage-rust",
		gnHasVariantTag("coverage_rust")+" && "+gnLacksVariantTag("coverage_clang"),
		gnLacksVariantTag("coverage_rust")+" || "+gnHasVariantTag("coverage_clang"),
	)
	registerVariantFeature(
		"profile-rust",
		gnHasVariantConfig("//build/config/profile:profile-rust")+" && "+gnLacksVariantConfig("//build/config/profile"),
		gnLacksVariantConfig("//build/config/profile:profile-rust")+" || "+gnHasVariantConfig("//build/config/profile"),
	)

	// Composite variant selectors in //build/bazel/config/select/.
	registerBoolPkg(
		"//build/bazel/config/select/is_coverage",
		"is_coverage",
		gnHasAnyVariantTag([]string{"coverage", "profile"}),
		gnLacksAllVariantTags([]string{"coverage", "profile"}),
	)
	registerBoolPkg(
		"//build/bazel/config/select/is_profile",
		"is_profile",
		gnHasVariantTag("profile"),
		gnLacksVariantTag("profile"),
	)
	sanitizerTags := []string{"asan", "lsan", "ubsan", "tsan", "hwasan"}
	registerBoolPkg(
		"//build/bazel/config/select/is_sanitizer",
		"is_sanitizer",
		gnHasAnyVariantTag(sanitizerTags),
		gnLacksAllVariantTags(sanitizerTags),
	)

	return conds
}

func gnHasVariantTag(tag string) string {
	return fmt.Sprintf("toolchain_variant.tags + [ %q ] - [ %q ] != toolchain_variant.tags", tag, tag)
}

func gnLacksVariantTag(tag string) string {
	return fmt.Sprintf("toolchain_variant.tags + [ %q ] - [ %q ] == toolchain_variant.tags", tag, tag)
}

func gnHasAnyVariantTag(tags []string) string {
	list := formatGNStringListInline(tags)
	return fmt.Sprintf("toolchain_variant.tags + %s - %s != toolchain_variant.tags", list, list)
}

func gnLacksAllVariantTags(tags []string) string {
	list := formatGNStringListInline(tags)
	return fmt.Sprintf("toolchain_variant.tags + %s - %s == toolchain_variant.tags", list, list)
}

func gnHasVariantConfig(cfg string) string {
	return fmt.Sprintf("toolchain_variant.configs + [ %q ] - [ %q ] != toolchain_variant.configs", cfg, cfg)
}

func gnLacksVariantConfig(cfg string) string {
	return fmt.Sprintf("toolchain_variant.configs + [ %q ] - [ %q ] == toolchain_variant.configs", cfg, cfg)
}

func formatGNStringListInline(items []string) string {
	quoted := make([]string, len(items))
	for i, item := range items {
		quoted[i] = fmt.Sprintf("%q", item)
	}
	return "[ " + strings.Join(quoted, ", ") + " ]"
}

// Returns true iff select call or conditional expression are found in the subtree of `expr`.
func hasBranching(expr syntax.Expr) bool {
	expr = unwrapParenExpr(expr)
	if isSelectCall(expr) {
		return true
	}
	if _, ok := expr.(*syntax.CondExpr); ok {
		return true
	}
	binaryExpr, ok := expr.(*syntax.BinaryExpr)
	if ok {
		return hasBranching(binaryExpr.X) || hasBranching(binaryExpr.Y)
	}
	return false
}

// Returns true iff the input expression is a select call.
func isSelectCall(expr syntax.Expr) bool {
	expr = unwrapParenExpr(expr)
	fn, ok := expr.(*syntax.CallExpr)
	if !ok {
		return false
	}
	ident, ok := fn.Fn.(*syntax.Ident)
	return ok && ident.Name == "select"
}

// Adds additional statements needed for `sdk_headers_for_internal_use`.
// While the files in GN's `sdk_headers_for_internal_use` are included
// in `public` (or `sources`), that is not the case for Bazel's
// `hdrs_for_internal_use`. To match the GN behavior, add all the files
// specified in `hdrs_for_internal_use` to `public` in the GN target.
// For more information, see `idk_cc_source_library()`.
func handle_sdk_headers_for_internal_use(ret []string, rhs []string, indentLevel int) []string {
	ret = append(ret, indent([]string{fmt.Sprintf("public += %s", rhs[0])}, indentLevel)...)
	ret = append(ret, indent(rhs[1:], indentLevel)...)
	return ret
}

// listConcatWithSelectToGN converts list concatenation containing `select()` or
// conditional expressions to GN statements using `op` (converting `"="` to
// `"+="` because callers emit `attrName = []` before the returned statements).
func listConcatWithSelectToGN(attrName string, op string, expr syntax.Expr, transformers []transformer) ([]string, error) {
	if op == "=" {
		op = "+="
	}
	for _, ts := range transformers {
		var err error
		expr, err = ts(expr)
		if err != nil {
			return nil, fmt.Errorf("applying special handler before converting list concatenation with select: %v", err)
		}
	}

	expr = unwrapParenExpr(expr)

	switch v := expr.(type) {
	case *syntax.CallExpr:
		return selectToGN(attrName, op, v, transformers)
	case *syntax.CondExpr:
		return condExprToGN(attrName, op, v, transformers)
	case *syntax.ListExpr:
		l, err := listExprToGN(v, transformers)
		if err != nil {
			return nil, fmt.Errorf("converting list expression: %v", err)
		}
		ret := append(
			[]string{fmt.Sprintf("%s %s %s", attrName, op, l[0])},
			l[1:]...,
		)

		if attrName == "sdk_headers_for_internal_use" {
			ret = handle_sdk_headers_for_internal_use(ret, l, 0)
		}

		return ret, nil
	case *syntax.BinaryExpr:
		if v.Op != syntax.PLUS {
			return nil, fmt.Errorf("only list concatenation are support, found unexpected operator %s", v.Op)
		}
		// Traversal order is important here. Left-first to ensure the order of list
		// items, which is important in attributes like copts.
		lhs, err := listConcatWithSelectToGN(attrName, op, v.X, transformers)
		if err != nil {
			return nil, fmt.Errorf("converting lhs of concatenation: %v", err)
		}
		rhs, err := listConcatWithSelectToGN(attrName, op, v.Y, transformers)
		if err != nil {
			return nil, fmt.Errorf("converting rhs of concatenation: %v", err)
		}
		return append(lhs, rhs...), nil
	case *syntax.Ident:
		l, err := identToGN(v)
		if err != nil {
			return nil, fmt.Errorf("converting identifier: %v", err)
		}
		ret := []string{fmt.Sprintf("%s %s %s", attrName, op, l[0])}

		if attrName == "sdk_headers_for_internal_use" {
			ret = handle_sdk_headers_for_internal_use(ret, l, 0)
		}

		return ret, nil

	default:
		return nil, fmt.Errorf("converting list concatenation with select to GN, want call expression, binary expression, list expression, or identifier, got %T", expr)
	}
}

// Convert select nodes (which are syntax.CallExpr) to GN fragments.
func selectToGN(attrName string, op string, expr *syntax.CallExpr, transformers []transformer) ([]string, error) {
	return selectWithConverterToGN(attrName, op, expr, func(e syntax.Expr) ([]string, error) {
		return exprToGN(e, transformers)
	})
}

// selectWithConverterToGN converts a Bazel `select()` call to GN
// `if`/`else if`/`else` blocks, converting each branch's value with
// `convertValue`.
func selectWithConverterToGN(attrName string, op string, expr *syntax.CallExpr, convertValue func(syntax.Expr) ([]string, error)) ([]string, error) {
	fn, ok := expr.Fn.(*syntax.Ident)
	if !ok || fn.Name != "select" {
		return nil, fmt.Errorf("want select call, got %v", expr.Fn)
	}
	if len(expr.Args) == 0 {
		return nil, fmt.Errorf("no args found for select, expect at least one arg")
	}
	dictArg, ok := unwrapParenExpr(expr.Args[0]).(*syntax.DictExpr)
	if !ok {
		return nil, fmt.Errorf("expected dictionary literal as first arg to select, got %T", expr.Args[0])
	}

	var ret []string
	hasIfBlock := false
	hasDefault := false
	for i, entry := range dictArg.List {
		e := entry.(*syntax.DictEntry)
		key, ok := e.Key.(*syntax.Literal)
		if !ok {
			return nil, fmt.Errorf("only literals are supported as keys in dictionaries in selects")
		}

		// key.Raw is quoted, so unquote to get the string value.
		selectCondition := key.Raw[1 : len(key.Raw)-1]

		var gnCondition string
		isDefault := selectCondition == defaultBazelSelectCondition
		if !isDefault {
			gnCondition, ok = bazelSelectConditionToGN[selectCondition]
			if !ok {
				return nil, fmt.Errorf("unknown Bazel select condition %q in select", selectCondition)
			}
			if hasDefault {
				return nil, fmt.Errorf("default select condition %q must be the last branch", defaultBazelSelectCondition)
			}
			if gnCondition == "false" {
				continue
			}
		}

		valueInGN, err := convertValue(e.Value)
		if err != nil {
			return nil, fmt.Errorf("converting dictionary value in select to GN: %v", err)
		}

		if isDefault {
			if hasDefault {
				return nil, fmt.Errorf("duplicate default select condition %q", selectCondition)
			}
			if i == 0 {
				return nil, fmt.Errorf("default select condition %q found with no other matching cases", selectCondition)
			}
			hasDefault = true
			if op == "+=" && len(valueInGN) == 2 && valueInGN[0] == "[" && valueInGN[1] == "]" {
				// The default case is just adding an empty list, so skip it.
				continue
			}
			if hasIfBlock {
				ret[len(ret)-1] += " else {"
			}
			// Otherwise all preceding conditions were statically false in GN,
			// so the default branch applies unconditionally below.
		} else if hasIfBlock {
			ret[len(ret)-1] += fmt.Sprintf(" else if (%s) {", gnCondition)
		} else {
			ret = append(ret, fmt.Sprintf("if (%s) {", gnCondition))
			hasIfBlock = true
		}

		indentLevel := 0
		if hasIfBlock {
			indentLevel = 1
		}
		ret = append(ret, indent(
			[]string{fmt.Sprintf("%s %s %s", attrName, op, valueInGN[0])},
			indentLevel,
		)...)
		ret = append(ret, indent(valueInGN[1:], indentLevel)...)

		if attrName == "sdk_headers_for_internal_use" {
			ret = handle_sdk_headers_for_internal_use(ret, valueInGN, indentLevel)
		}

		if hasIfBlock {
			ret = append(ret, "}")
		}
	}

	if len(expr.Args) > 1 {
		noMatchError, ok := expr.Args[1].(*syntax.BinaryExpr)
		if !ok || noMatchError.X.(*syntax.Ident).Name != "no_match_error" {
			return nil, fmt.Errorf("the second arg of select must be `no_match_error`, got %q", noMatchError.X.(*syntax.Ident).Name)
		}

		errStr, ok := noMatchError.Y.(*syntax.Literal)
		if !ok {
			return nil, fmt.Errorf("value of `no_match_error` must be a literal string, got %T", noMatchError.Y)
		}

		if !hasDefault {
			if hasIfBlock {
				ret[len(ret)-1] += " else {"
				ret = append(ret, indent(
					[]string{
						// NOTE: raw is quoted so we don't need to quote again.
						fmt.Sprintf("assert(false, %s)", errStr.Raw),
					}, 1)...,
				)
				ret = append(ret, "}")
			} else {
				// NOTE: raw is quoted so we don't need to quote again.
				ret = append(ret, fmt.Sprintf("assert(false, %s)", errStr.Raw))
			}
		}
	}
	return ret, nil
}

// condExprToGN converts conditional expressions (syntax.CondExpr) to GN fragments.
func condExprToGN(attrName string, op string, expr *syntax.CondExpr, transformers []transformer) ([]string, error) {
	gnConditionLines, err := exprToGN(expr.Cond, nil)
	if err != nil {
		return nil, fmt.Errorf("converting condition in cond expr to GN: %v", err)
	}
	if len(gnConditionLines) != 1 {
		return nil, fmt.Errorf("expected single line for condition, got %d lines", len(gnConditionLines))
	}
	gnCondition := gnConditionLines[0]

	var trueInGN []string
	if hasBranching(expr.True) {
		lines, err := listConcatWithSelectToGN(attrName, op, expr.True, transformers)
		if err != nil {
			return nil, fmt.Errorf("converting true branch in conditional to GN: %v", err)
		}
		if op == "=" {
			trueInGN = append([]string{fmt.Sprintf("%s = []", attrName)}, lines...)
		} else {
			trueInGN = lines
		}
	} else {
		lines, err := exprToGN(expr.True, transformers)
		if err != nil {
			return nil, fmt.Errorf("converting true branch in conditional to GN: %v", err)
		}
		trueInGN = append([]string{fmt.Sprintf("%s %s %s", attrName, op, lines[0])}, lines[1:]...)
		if attrName == "sdk_headers_for_internal_use" {
			trueInGN = handle_sdk_headers_for_internal_use(trueInGN, lines, 0)
		}
	}

	var falseInGN []string
	if hasBranching(expr.False) {
		lines, err := listConcatWithSelectToGN(attrName, op, expr.False, transformers)
		if err != nil {
			return nil, fmt.Errorf("converting false branch in conditional to GN: %v", err)
		}
		if op == "=" {
			falseInGN = append([]string{fmt.Sprintf("%s = []", attrName)}, lines...)
		} else {
			falseInGN = lines
		}
	} else {
		lines, err := exprToGN(expr.False, transformers)
		if err != nil {
			return nil, fmt.Errorf("converting false branch in conditional to GN: %v", err)
		}
		if op == "+=" && len(lines) == 2 && lines[0] == "[" && lines[1] == "]" {
			falseInGN = nil
		} else {
			falseInGN = append([]string{fmt.Sprintf("%s %s %s", attrName, op, lines[0])}, lines[1:]...)
			if attrName == "sdk_headers_for_internal_use" {
				falseInGN = handle_sdk_headers_for_internal_use(falseInGN, lines, 0)
			}
		}
	}

	var ret []string
	ret = append(ret, fmt.Sprintf("if (%s) {", gnCondition))
	ret = append(ret, indent(trueInGN, 1)...)

	if falseInGN == nil {
		ret = append(ret, "}")
	} else {
		ret = append(ret, "} else {")
		ret = append(ret, indent(falseInGN, 1)...)
		ret = append(ret, "}")
	}

	return ret, nil
}
