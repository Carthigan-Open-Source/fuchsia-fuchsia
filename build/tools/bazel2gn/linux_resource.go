// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"errors"
	"fmt"
	"slices"
	"strings"

	"go.starlark.net/syntax"
)

const (
	// Internal keyword argument attached by `resolveLinuxResourceTargets` when
	// a same-file binary target referenced by `linux_resource` produces a GN
	// output file whose name differs from its target name. `$` is invalid in
	// Starlark identifiers, so user `BUILD.bazel` files can never pass it.
	internalBinOutputNameAttr = "$bin_output_name"
)

var (
	allowedLinuxResourceAttrs = map[string]bool{
		"name":                    true,
		"src":                     true,
		"dest":                    true,
		"testonly":                true,
		"visibility":              true,
		"tags":                    true,
		"target_compatible_with":  true,
		internalBinOutputNameAttr: true,
	}

	osTargetConstraints = map[string]bool{
		"@platforms//os:fuchsia":                       true,
		"//build/bazel/platforms:linux_flavor_starnix": true,
		"HOST_CONSTRAINTS":                             true,
		"HOST_OS_CONSTRAINTS":                          true,
	}
)

func isLinuxResourceBinaryRule(rule string) bool {
	switch rule {
	case "cc_binary", "fx_cc_binary", "fx_cc_test_binary", "vulkan_executable", "vulkan_test", "rustc_binary", "rust_binary":
		return true
	default:
		return false
	}
}

func hasRawOutputNameAttr(rawAttrs []string) bool {
	for _, raw := range rawAttrs {
		if strings.HasPrefix(strings.TrimSpace(raw), "output_name") {
			return true
		}
	}
	return false
}

// resolveLinuxResourceTargets prepares a parsed `BUILD.bazel` file so Starnix
// `linux_resource()` targets and their same-file Linux binaries convert cleanly
// to GN:
//
//  1. Records `bin_output_name` on each un-skipped `linux_resource()` whose
//     `src` refers to an un-skipped
//     binary target in the same file with a non-default GN output filename
//     (for example, `rustc_binary` with `crate_name` / `binary_name`, or
//     `fx_cc_binary(linkshared = True)`).
//  2. Adds `"//build/bazel/platforms:linux_flavor_starnix"` to
//     `target_compatible_with` (wrapping the generated GN target in
//     `if (is_linux && !is_host) { ... }`) on any un-skipped binary in the same
//     file that is referenced by `linux_resource()` and has no other GN
//     consumers in the file, so Linux-only `configs` / `sources` are not
//     evaluated in Fuchsia or host toolchains.
func resolveLinuxResourceTargets(f *syntax.File) error {
	return resolveLinuxResourceTargetsWithConfig(f, nil)
}

func resolveLinuxResourceTargetsWithConfig(f *syntax.File, cfg *Config) error {
	gnBins, err := indexGNBinariesWithConfig(f, cfg)
	if err != nil {
		return err
	}

	linuxResBins := map[string]bool{}
	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok || fn.Name != "linux_resource" {
			continue
		}
		stmtSkipped, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}

		var extraArgs []syntax.Expr
		for _, arg := range call.Args {
			argSkipped, err := hasSkipAnnotation(arg)
			if err != nil {
				return err
			}
			if argSkipped {
				continue
			}
			name, ok := attrName(arg)
			if !ok {
				continue
			}
			kv := arg.(*syntax.BinaryExpr)
			switch name {
			case "src":
				if binTarget, ok := localTargetFromLinuxResourceExpr(kv, kv.Y); ok {
					linuxResBins[binTarget] = true
					if !stmtSkipped {
						if gnOut, exists := gnBins[binTarget]; exists && gnOut.allowRenamed && gnOut.outFile != binTarget {
							extraArgs = append(extraArgs, attrExpr(internalBinOutputNameAttr, stringLiteral(gnOut.outFile)))
						}
					}
				}
			}
		}
		if len(extraArgs) > 0 {
			call.Args = append(call.Args, extraArgs...)
		}
	}

	if len(linuxResBins) == 0 {
		return nil
	}

	otherGNConsumers := map[string]bool{}
	for _, stmt := range f.Stmts {
		stmtSkipped, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}
		if stmtSkipped {
			continue
		}
		if assign, ok := stmt.(*syntax.AssignStmt); ok {
			walkLocalLabelRefs(assign.RHS, func(target string) {
				otherGNConsumers[target] = true
			})
			continue
		}
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok {
			continue
		}
		if fn.Name == "linux_resource" || fn.Name == "package" || cfg.isNoGNEquivalent(fn.Name) {
			continue
		}
		var binName string
		if isLinuxResourceBinaryRule(fn.Name) {
			binName, _ = callStringAttr(call, "name")
		}
		for _, arg := range call.Args {
			if skip, err := hasSkipAnnotation(arg); err != nil || skip {
				continue
			}
			attr, ok := attrName(arg)
			if !ok || attr == "name" || attr == "visibility" {
				continue
			}
			kv := arg.(*syntax.BinaryExpr)
			if (attr == "with_unit_tests" || attr == "with_host_unit_tests") && binName != "" {
				if rhsIdent, ok := unwrapParenExpr(kv.Y).(*syntax.Ident); !ok || rhsIdent.Name != "False" {
					otherGNConsumers[binName] = true
				}
			}
			walkLocalLabelRefs(kv.Y, func(target string) {
				otherGNConsumers[target] = true
			})
		}
	}

	for _, stmt := range f.Stmts {
		stmtSkipped, err := hasSkipAnnotation(stmt)
		if err != nil || stmtSkipped {
			continue
		}
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok || !isLinuxResourceBinaryRule(fn.Name) {
			continue
		}
		binName, ok := callStringAttr(call, "name")
		if !ok || !linuxResBins[binName] || otherGNConsumers[binName] {
			continue
		}
		ensureLinuxTargetCompatibleWith(call)
	}

	return nil
}

func stripLabelToolchain(label string) string {
	if strings.HasSuffix(label, ")") {
		if idx := strings.LastIndexByte(label, '('); idx >= 0 {
			return label[:idx]
		}
	}
	return label
}

func localTargetFromLinuxResourceExpr(owner syntax.Node, expr syntax.Expr) (string, bool) {
	if _, hasRaw := overwrittenRawOnAny(owner, expr); hasRaw {
		return "", false
	}
	if path, hasPath := overwrittenPathOnAny(owner, expr); hasPath {
		if target, ok := strings.CutPrefix(stripLabelToolchain(path), ":"); ok && target != "" {
			return target, true
		}
		return "", false
	}
	val, err := stringLiteralValue(expr)
	if err != nil {
		return "", false
	}
	target, ok := strings.CutPrefix(stripLabelToolchain(val), ":")
	return target, ok && target != ""
}

func walkLocalLabelRefs(root syntax.Node, visit func(target string)) {
	if root == nil {
		return
	}
	syntax.Walk(root, func(n syntax.Node) bool {
		if n == nil {
			return false
		}
		if skip, err := hasSkipAnnotation(n); err == nil && skip {
			return false
		}
		lit, ok := n.(*syntax.Literal)
		if !ok {
			return true
		}
		label := ""
		if overwritten, hasOverwrite := overwrittenPath(lit); hasOverwrite {
			label = overwritten
		} else if s, isStr := lit.Value.(string); isStr {
			label = s
		}
		label = stripLabelToolchain(label)
		if target, ok := strings.CutPrefix(label, ":"); ok && target != "" {
			visit(target)
			if base, hasTest := strings.CutSuffix(target, "_test"); hasTest && base != "" {
				visit(base)
			}
		}
		return true
	})
}

func ensureLinuxTargetCompatibleWith(call *syntax.CallExpr) {
	for _, arg := range call.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			continue
		}
		attr, ok := attrName(arg)
		if !ok || attr != "target_compatible_with" {
			continue
		}
		kv := arg.(*syntax.BinaryExpr)
		list, ok := unwrapParenExpr(kv.Y).(*syntax.ListExpr)
		if !ok {
			return
		}
		for _, elem := range list.List {
			switch v := unwrapParenExpr(elem).(type) {
			case *syntax.Literal:
				if s, isStr := v.Value.(string); isStr && osTargetConstraints[s] {
					return
				}
			case *syntax.Ident:
				if osTargetConstraints[v.Name] {
					return
				}
			}
		}
		list.List = append([]syntax.Expr{stringLiteral("//build/bazel/platforms:linux_flavor_starnix")}, slices.Clone(list.List)...)
		return
	}
	call.Args = append(call.Args, attrExpr(
		"target_compatible_with",
		&syntax.ListExpr{List: []syntax.Expr{stringLiteral("//build/bazel/platforms:linux_flavor_starnix")}},
	))
}

// linuxResourceToGN converts a Bazel `linux_resource()` rule call to a GN
// `linux_resource()` target (defined in //src/starnix/build/linux_resource.gni).
func linuxResourceToGN(call *syntax.CallExpr) ([]string, error) {
	var name, binOutputName string
	var srcArg, destArg *syntax.BinaryExpr
	var testonlyArg, tagsArg, visArg *syntax.BinaryExpr
	var wrappingConditions []string

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return nil, fmt.Errorf("linux_resource only accepts keyword arguments, got %T", arg)
		}
		shouldSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return nil, fmt.Errorf("failed to check skip annotation: %v", err)
		}
		if shouldSkip {
			continue
		}
		if hasRawAttributeAnnotation(binaryExpr) {
			return nil, errors.New("found raw_attribute annotation on attribute, it should be above the target definition to take effect")
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return nil, fmt.Errorf("expected identifier for argument name, got %T", binaryExpr.X)
		}
		if !allowedLinuxResourceAttrs[ident.Name] {
			return nil, fmt.Errorf("bazel2gn doesn't support attribute %q of linux_resource; use # @bazel2gn:skip and write the GN copy by hand", ident.Name)
		}

		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("linux_resource name: %v", err)
			}
		case "src":
			srcArg = binaryExpr
		case "dest":
			destArg = binaryExpr
		case internalBinOutputNameAttr:
			binOutputName, _ = stringLiteralValue(binaryExpr.Y)
		case "testonly":
			testonlyArg = binaryExpr
		case "tags":
			tagsArg = binaryExpr
		case "visibility":
			visArg = binaryExpr
		case "target_compatible_with":
			wrappingConditions, err = targetCompatibleWithToGNConditions(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("converting Bazel target_compatible_with to GN conditions: %v", err)
			}
		}
	}

	if name == "" {
		return nil, errors.New("missing `name` attribute in linux_resource")
	}

	if srcArg == nil || isNoneIdent(srcArg.Y) {
		return nil, fmt.Errorf("missing `src` attribute in linux_resource %q", name)
	}
	srcGN, err := linuxResourceLabelToGN(srcArg, srcArg.Y, "src", name)
	if err != nil {
		return nil, err
	}
	if destArg == nil {
		return nil, fmt.Errorf("missing `dest` attribute in linux_resource %q", name)
	}
	destVal, err := validateLinuxResourceDest(destArg.Y, "dest", name)
	if err != nil {
		return nil, err
	}

	ret := []string{fmt.Sprintf("linux_resource(%s) {", gnQuote(name))}

	if testonlyArg != nil {
		lines, err := attrAssignmentToGN(testonlyArg, "linux_resource", nil, false, false)
		if err != nil {
			return nil, fmt.Errorf("converting linux_resource testonly: %v", err)
		}
		ret = append(ret, indent(lines, 1)...)
	}

	ret = append(ret, indent([]string{fmt.Sprintf("src = %s", srcGN)}, 1)...)
	if binOutputName != "" {
		ret = append(ret, indent([]string{fmt.Sprintf("bin_output_name = %s", gnQuote(binOutputName))}, 1)...)
	}
	ret = append(ret, indent([]string{fmt.Sprintf("dest = %s", gnQuote(destVal))}, 1)...)

	if tagsArg != nil {
		lines, err := attrAssignmentToGN(tagsArg, "linux_resource", nil, false, false)
		if err != nil {
			return nil, fmt.Errorf("converting linux_resource tags: %v", err)
		}
		ret = append(ret, indent(lines, 1)...)
	}

	if visArg != nil {
		lines, err := attrAssignmentToGN(visArg, "linux_resource", nil, false, false)
		if err != nil {
			return nil, fmt.Errorf("converting linux_resource visibility: %v", err)
		}
		ret = append(ret, indent(lines, 1)...)
	}

	ret = append(ret, "}")
	if len(wrappingConditions) > 0 {
		ret = append([]string{
			fmt.Sprintf("if (%s) {", strings.Join(wrappingConditions, " && ")),
		}, indent(ret, 1)...)
		ret = append(ret, "}")
	}
	return ret, nil
}

func isNoneIdent(expr syntax.Expr) bool {
	ident, ok := unwrapParenExpr(expr).(*syntax.Ident)
	return ok && ident.Name == "None"
}

func overwrittenPathOnAny(nodes ...syntax.Node) (string, bool) {
	for _, n := range nodes {
		if n == nil || n.Comments() == nil {
			continue
		}
		for _, c := range n.Comments().Suffix {
			if after, ok := strings.CutPrefix(c.Text, pathOverwriteAnnotationPrefix); ok {
				return strings.TrimSpace(after), true
			}
		}
	}
	return "", false
}

func overwrittenRawOnAny(nodes ...syntax.Node) (string, bool) {
	for _, n := range nodes {
		if raw, ok := overwrittenRaw(n); ok {
			return raw, true
		}
	}
	return "", false
}

func linuxResourceLabelToGN(owner syntax.Node, expr syntax.Expr, attr, targetName string) (string, error) {
	if raw, ok := overwrittenRawOnAny(owner, expr); ok {
		return raw, nil
	}
	if path, ok := overwrittenPathOnAny(owner, expr); ok {
		return gnQuote(path), nil
	}
	lit, ok := unwrapParenExpr(expr).(*syntax.Literal)
	if !ok {
		return "", fmt.Errorf("linux_resource %q %s must be a string literal label, got %T", targetName, attr, expr)
	}
	if _, isStr := lit.Value.(string); !isStr {
		return "", fmt.Errorf("linux_resource %q %s must be a string literal label, got %s", targetName, attr, strings.TrimSpace(lit.Raw))
	}
	cloned := *lit
	transformed, err := bazelDepToGN(&cloned)
	if err != nil {
		return "", fmt.Errorf("linux_resource %q %s: %v", targetName, attr, err)
	}
	return transformed.(*syntax.Literal).Raw, nil
}

func validateLinuxResourceDest(expr syntax.Expr, attr, targetName string) (string, error) {
	dest, err := stringLiteralValue(expr)
	if err != nil {
		return "", fmt.Errorf("linux_resource %q %s: %v", targetName, attr, err)
	}
	if dest == "" {
		return "", fmt.Errorf("linux_resource %q %s must not be empty", targetName, attr)
	}
	if strings.HasPrefix(dest, "/") {
		return "", fmt.Errorf("linux_resource %q %s %q must not start with \"/\"", targetName, attr, dest)
	}
	return dest, nil
}
