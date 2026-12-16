// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"fmt"
	"path"
	"strings"

	"go.starlark.net/syntax"
)

// gzipRule is the rule from //build/tools/gzip:gzip.bzl, which is converted
// to a GN `gzip()` target (defined in //build/tools/gzip/gzip.gni).
const gzipRule = "gzip"

// gzipOutputGNPath returns the GN path of the output of a `gzip()`, i.e. its
// `output` under `$target_gen_dir`.
func gzipOutputGNPath(call *syntax.CallExpr) (string, error) {
	for _, arg := range call.Args {
		attr, ok := attrName(arg)
		if !ok || attr != "output" {
			continue
		}
		out, err := stringLiteralValue(arg.(*syntax.BinaryExpr).Y)
		if err != nil {
			return "", fmt.Errorf("%s output: %v", gzipRule, err)
		}
		if out == "" || strings.HasPrefix(out, ":") {
			return "", fmt.Errorf("%s output %q must be a path in the package", gzipRule, out)
		}
		out = path.Clean(out)
		if out == "." || out == ".." || path.IsAbs(out) || strings.HasPrefix(out, "../") {
			return "", fmt.Errorf("%s output %q must be a path in the package", gzipRule, out)
		}
		return "$target_gen_dir/" + out, nil
	}
	return "", fmt.Errorf("missing `output` attribute in %s", gzipRule)
}

// gzipSrcToGNInput converts the `src` of a `gzip()` to the value of GN
// `input`.
//
// Only a source file in the package is supported. A label can name a target
// that generates the file, and the GN `gzip()` would then also need that
// target in its `deps`. `validateGzipSources()` rejects the names that Bazel
// resolves to a target or a generated file of the same file.
func gzipSrcToGNInput(expr syntax.Expr) (string, error) {
	src, err := stringLiteralValue(expr)
	if err != nil {
		return "", err
	}
	if src == "" || strings.HasPrefix(src, ":") || strings.HasPrefix(src, "@") || strings.Contains(src, "//") {
		return "", fmt.Errorf("%q must be a source file in the package, not a label", src)
	}
	src = path.Clean(src)
	if src == "." || src == ".." || path.IsAbs(src) || strings.HasPrefix(src, "../") {
		return "", fmt.Errorf("%q must be a source file in the package", src)
	}
	return src, nil
}

// stringLiteralsOf returns the string literals of `expr`, which is a string
// literal or a list of them. Other expressions give no string.
func stringLiteralsOf(expr syntax.Expr) []string {
	expr = unwrapParenExpr(expr)
	if s, err := stringLiteralValue(expr); err == nil {
		return []string{s}
	}
	list, ok := expr.(*syntax.ListExpr)
	if !ok {
		return nil
	}
	var out []string
	for _, elem := range list.List {
		if s, err := stringLiteralValue(elem); err == nil {
			out = append(out, s)
		}
	}
	return out
}

// validateGzipSources returns an error when the `src` of a `gzip()` is a name
// that Bazel resolves to a target or to a generated file of the same
// BUILD.bazel file, instead of a source file.
//
// GN would take such a name as a source file in the package, which does not
// exist, and the GN `gzip()` would lack the target that generates the file in
// its `deps`. `gzipSrcToGNInput()` rejects the other labels.
func validateGzipSources(f *syntax.File) error {
	type gzipTarget struct {
		stmt syntax.Stmt
		call *syntax.CallExpr
	}
	var gzips []gzipTarget

	// targetRules maps the name of each target of the file to its rule, and
	// generatedBy maps each declared output file to the target that generates
	// it. Targets that bazel2gn skips exist in Bazel too, so they are included.
	targetRules := map[string]string{}
	generatedBy := map[string]string{}
	for _, stmt := range f.Stmts {
		call, rule := ruleCall(stmt)
		if call == nil {
			continue
		}
		name, ok := callStringAttr(call, "name")
		if !ok || name == "" {
			continue
		}
		targetRules[name] = rule
		for _, arg := range call.Args {
			attr, ok := attrName(arg)
			if !ok {
				continue
			}
			// `out` and `outs` declare output files by convention, for example
			// in `copy_file()`, `write_file()`, `compiled_action()` and
			// `genrule()`. `gzip()` uses `output`.
			if attr != "out" && attr != "outs" && !(rule == gzipRule && attr == "output") {
				continue
			}
			for _, out := range stringLiteralsOf(arg.(*syntax.BinaryExpr).Y) {
				generatedBy[path.Clean(out)] = name
			}
		}
		if rule != gzipRule {
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return stmtError(stmt, err)
		}
		if !skip {
			gzips = append(gzips, gzipTarget{stmt: stmt, call: call})
		}
	}

	for _, gz := range gzips {
		// `gzipToGN()` reports a `src` that is missing or not a string literal.
		src, ok := callStringAttr(gz.call, "src")
		if !ok || src == "" {
			continue
		}
		name, _ := callStringAttr(gz.call, "name")
		if rule, ok := targetRules[src]; ok {
			return stmtError(gz.stmt, fmt.Errorf(
				"%s %q: src %q names the %s() target %q of the same file, not a source file; use # @bazel2gn:skip and write the GN copy by hand",
				gzipRule, name, src, rule, src))
		}
		if target, ok := generatedBy[path.Clean(src)]; ok {
			return stmtError(gz.stmt, fmt.Errorf(
				"%s %q: src %q is an output of the target %q of the same file, not a source file; use # @bazel2gn:skip and write the GN copy by hand",
				gzipRule, name, src, target))
		}
	}
	return nil
}

// gzipToGN converts a Bazel `gzip()` call to a GN `gzip()` that writes the
// same bytes to `$target_gen_dir/<output>`.
//
// Same-file `resource()` targets that use the output as their source are
// pointed at the generated path by `resolveResourceTargets()`.
func gzipToGN(call *syntax.CallExpr) ([]string, error) {
	var name, input string
	var testonly, visArg *syntax.BinaryExpr
	var wrappingConditions []string
	hasSrc := false

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return nil, fmt.Errorf("%s only accepts keyword arguments, got %T", gzipRule, arg)
		}
		shouldSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return nil, fmt.Errorf("failed to check skip annotation: %v", err)
		}
		// Every supported attribute is needed to write the GN `gzip()`, so
		// only the whole target can be skipped.
		if shouldSkip {
			return nil, fmt.Errorf("skip annotation on attributes is not supported on %s; use # @bazel2gn:skip on the target instead", gzipRule)
		}
		// The GN `gzip()` is written from the attributes below only, so a
		// raw attribute would be dropped.
		if hasRawAttributeAnnotation(binaryExpr) {
			return nil, fmt.Errorf("raw_attribute annotation is not supported on %s", gzipRule)
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return nil, fmt.Errorf("expected identifier for argument name, got %T", binaryExpr.X)
		}

		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("%s name: %v", gzipRule, err)
			}
		case "src":
			input, err = gzipSrcToGNInput(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("%s src: %v; use # @bazel2gn:skip and write the GN copy by hand", gzipRule, err)
			}
			hasSrc = true
		case "output":
			// Converted by `gzipOutputGNPath()` below.
		case "testonly":
			testonly = binaryExpr
		case "visibility":
			visArg = binaryExpr
		case "target_compatible_with":
			wrappingConditions, err = targetCompatibleWithToGNConditions(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("converting Bazel target_compatible_with to GN conditions: %v", err)
			}
		case "tags":
			// Bazel tags have no GN meaning for compressed files.
		default:
			return nil, fmt.Errorf("bazel2gn doesn't support attribute %q of %s; use # @bazel2gn:skip and write the GN copy by hand", ident.Name, gzipRule)
		}
	}

	if name == "" {
		return nil, fmt.Errorf("missing `name` attribute in %s", gzipRule)
	}
	if !hasSrc {
		return nil, fmt.Errorf("missing `src` attribute in %s %q", gzipRule, name)
	}
	output, err := gzipOutputGNPath(call)
	if err != nil {
		return nil, fmt.Errorf("%s %q: %v", gzipRule, name, err)
	}

	var body []string
	if testonly != nil {
		lines, err := attrAssignmentToGN(testonly, gzipRule, nil /*compiledActionOutputs*/, false /*appendDeps*/, false /*hasWithUnitTests*/)
		if err != nil {
			return nil, fmt.Errorf("converting %s testonly: %v", gzipRule, err)
		}
		body = append(body, lines...)
	}
	body = append(body,
		"input = "+gnQuote(input),
		"output = "+gnQuote(output),
	)
	if visArg != nil {
		lines, err := attrAssignmentToGN(visArg, gzipRule, nil /*compiledActionOutputs*/, false /*appendDeps*/, false /*hasWithUnitTests*/)
		if err != nil {
			return nil, fmt.Errorf("converting %s visibility: %v", gzipRule, err)
		}
		body = append(body, lines...)
	}

	ret := []string{fmt.Sprintf("gzip(%s) {", gnQuote(name))}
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
