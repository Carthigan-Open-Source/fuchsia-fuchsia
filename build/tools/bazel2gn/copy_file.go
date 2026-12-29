// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"errors"
	"fmt"
	"path"
	"strings"

	"go.starlark.net/syntax"
)

// copyFileRule is the Skylib rule from @bazel_skylib//rules:copy_file.bzl,
// which is converted to a GN `copy()` target.
const copyFileRule = "copy_file"

var allowedCopyFileAttrs = map[string]bool{
	"name":                   true,
	"src":                    true,
	"out":                    true,
	"allow_symlink":          true,
	"is_executable":          true,
	"testonly":               true,
	"visibility":             true,
	"tags":                   true,
	"target_compatible_with": true,
	"applicable_licenses":    true,
	"exec_properties":        true,
	generatedDepsAttr:        true,
}

// ccLibraryRulesWithPublicDeps are C/C++ library rules whose Bazel `deps` map
// to GN `public_deps` and `implementation_deps` map to GN `deps`.
var ccLibraryRulesWithPublicDeps = map[string]bool{
	"cc_library":               true,
	"devicetree_visitor":       true,
	"fx_cc_library":            true,
	"fx_cc_library_headers":    true,
	"fx_cc_shared_library":     true,
	"fx_cc_shared_library_zx":  true,
	"fx_cc_source_library_zx":  true,
	"fx_cc_static_library_zx":  true,
	"icu_source_set":           true,
	"idk_cc_shared_library":    true,
	"idk_cc_shared_library_zx": true,
	"idk_cc_static_library":    true,
	"idk_cc_static_library_zx": true,
}

// idkRulesRejectingCopyFileSrcsAndHdrs are IDK source library rules whose GN
// `sdk_source_set()` appends "_sdk" to all `deps` and `public_deps` labels,
// which fails when referencing a `copy()` target.
var idkRulesRejectingCopyFileSrcsAndHdrs = map[string]bool{
	"idk_cc_source_library":    true,
	"idk_cc_source_library_zx": true,
}

// idkPrebuiltRulesRejectingCopyFileHdrs are IDK prebuilt library rules whose
// GN templates append "_sdk" to `public_deps` labels.
var idkPrebuiltRulesRejectingCopyFileHdrs = map[string]bool{
	"idk_cc_shared_library":    true,
	"idk_cc_shared_library_zx": true,
	"idk_cc_static_library":    true,
	"idk_cc_static_library_zx": true,
}

// ccBinaryAndSharedRules are C/C++ binary and shared library rules whose Bazel
// `deps` map directly to GN `deps`.
var ccBinaryAndSharedRules = map[string]bool{
	"cc_binary":               true,
	"cc_binary_host_tool":     true,
	"fuchsia_cc_dso":          true,
	"fx_cc_binary":            true,
	"fx_cc_test_binary":       true,
	"icu_executable":          true,
	"idk_cc_binary_host_tool": true,
	"vulkan_executable":       true,
	"vulkan_test":             true,
	// The GN template forwards `deps` to its Linux executable.
	"starnix_linux_executable": true,
}

// validateCopyFile validates a Bazel `copy_file()` call before conversion to
// GN `copy()`.
func validateCopyFile(call *syntax.CallExpr) error {
	var name string
	var hasSrc, hasOut bool

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return fmt.Errorf("%s only accepts keyword arguments, got %T", copyFileRule, arg)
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
		if !allowedCopyFileAttrs[ident.Name] {
			return fmt.Errorf("bazel2gn doesn't support attribute %q of %s; use # @bazel2gn:skip and write the GN copy by hand", ident.Name, copyFileRule)
		}

		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return fmt.Errorf("%s name: %v", copyFileRule, err)
			}
		case "src":
			hasSrc = true
			if _, hasRaw := overwrittenRaw(binaryExpr); !hasRaw {
				if err := validateCopyFileSrcExpr(binaryExpr.Y); err != nil {
					return err
				}
			}
		case "out":
			hasOut = true
			if _, hasRaw := overwrittenRaw(binaryExpr); !hasRaw {
				if _, _, err := copyFileOutAttrPaths(binaryExpr); err != nil {
					return err
				}
			}
		case "allow_symlink":
			rhsIdent, ok := unwrapParenExpr(binaryExpr.Y).(*syntax.Ident)
			if !ok || (rhsIdent.Name != "True" && rhsIdent.Name != "False" && rhsIdent.Name != "None") {
				return fmt.Errorf("%s allow_symlink must be True, False, or None, got %T; use # @bazel2gn:skip and write the GN copy by hand", copyFileRule, binaryExpr.Y)
			}
		case "is_executable":
			rhsIdent, ok := unwrapParenExpr(binaryExpr.Y).(*syntax.Ident)
			if !ok || rhsIdent.Name != "False" {
				return fmt.Errorf("bazel2gn doesn't support is_executable = True on %s; use # @bazel2gn:skip and write the GN copy by hand", copyFileRule)
			}
		}
	}

	if name == "" {
		return fmt.Errorf("missing `name` attribute in %s", copyFileRule)
	}
	if !hasSrc {
		return fmt.Errorf("missing `src` attribute in %s %q", copyFileRule, name)
	}
	if !hasOut {
		return fmt.Errorf("missing `out` attribute in %s %q", copyFileRule, name)
	}
	return nil
}

func validateCopyFileSrcExpr(expr syntax.Expr) error {
	return validateCopyFileSrcBranch(expr, false)
}

func validateCopyFileSrcBranch(expr syntax.Expr, inSelect bool) error {
	switch v := unwrapParenExpr(expr).(type) {
	case *syntax.Literal:
		s, ok := v.Value.(string)
		if !ok {
			return fmt.Errorf("%s src must be a string label, got %s", copyFileRule, v.Raw)
		}
		if s == "" {
			return fmt.Errorf("%s src must not be empty", copyFileRule)
		}
		return nil
	case *syntax.Ident:
		return nil
	case *syntax.CondExpr:
		if inSelect {
			return fmt.Errorf("%s src: conditional expressions inside select() are not supported; use # @bazel2gn:skip and write the GN copy by hand", copyFileRule)
		}
		if err := validateCopyFileSrcBranch(v.True, false); err != nil {
			return err
		}
		return validateCopyFileSrcBranch(v.False, false)
	case *syntax.CallExpr:
		if isSelectCall(v) && len(v.Args) >= 1 {
			if dict, ok := unwrapParenExpr(v.Args[0]).(*syntax.DictExpr); ok {
				for _, entry := range dict.List {
					if kv, ok := entry.(*syntax.DictEntry); ok {
						if err := validateCopyFileSrcBranch(kv.Value, true); err != nil {
							return err
						}
					}
				}
				return nil
			}
		}
		return fmt.Errorf("%s src: unsupported call expression; use # @bazel2gn:skip and write the GN copy by hand", copyFileRule)
	case *syntax.ListExpr:
		return fmt.Errorf("%s src must be a single file label, not a list", copyFileRule)
	default:
		return fmt.Errorf("%s src: unsupported expression %T; use # @bazel2gn:skip and write the GN copy by hand", copyFileRule, expr)
	}
}

// copyFileOutPaths returns the validated package-relative `out` path and its
// GN output path (`$target_gen_dir/<out>` or its `path_overwrite` value) for a
// `copy_file()` call.
func copyFileOutPaths(call *syntax.CallExpr) (string, string, error) {
	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			continue
		}
		if skip, err := hasSkipAnnotation(binaryExpr); err != nil || skip {
			continue
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok || ident.Name != "out" {
			continue
		}
		if _, hasRaw := overwrittenRaw(binaryExpr); hasRaw {
			return "", "", errors.New("copy_file out uses raw_overwrite")
		}
		return copyFileOutAttrPaths(binaryExpr)
	}
	return "", "", fmt.Errorf("missing `out` attribute in %s", copyFileRule)
}

func copyFileOutAttrPaths(owner *syntax.BinaryExpr) (string, string, error) {
	lit, ok := unwrapParenExpr(owner.Y).(*syntax.Literal)
	if !ok {
		return "", "", fmt.Errorf("%s out must be a string literal, got %T", copyFileRule, owner.Y)
	}
	rawOut, ok := lit.Value.(string)
	if !ok {
		return "", "", fmt.Errorf("%s out must be a string literal, got %s", copyFileRule, lit.Raw)
	}
	if rawOut == "" || strings.HasPrefix(rawOut, ":") || path.IsAbs(rawOut) {
		return "", "", fmt.Errorf("%s out %q must be a path in the package", copyFileRule, rawOut)
	}
	cleanOut := path.Clean(rawOut)
	if cleanOut == "." || cleanOut == ".." || strings.HasPrefix(cleanOut, "../") {
		return "", "", fmt.Errorf("%s out %q must be a path in the package", copyFileRule, rawOut)
	}
	if overwritten, hasOverwrite := overwrittenPathOnAny(owner, lit); hasOverwrite {
		return cleanOut, overwritten, nil
	}
	return cleanOut, "$target_gen_dir/" + cleanOut, nil
}

// copyFileOutTransformer converts the `out` attribute of `copy_file()` to its
// GN path (`$target_gen_dir/<out>` or `@bazel2gn:path_overwrite`), keeping
// `lit.Value` unchanged so `bazelExprToGNList` re-traversals stay idempotent.
func copyFileOutTransformer(owner *syntax.BinaryExpr) transformer {
	return func(expr syntax.Expr) (syntax.Expr, error) {
		lit, ok := unwrapParenExpr(expr).(*syntax.Literal)
		if !ok {
			return expr, nil
		}
		_, gnPath, err := copyFileOutAttrPaths(owner)
		if err != nil {
			return nil, err
		}
		lit.Raw = gnQuote(gnPath)
		return lit, nil
	}
}

// copyFileSrcTransformer converts the `src` attribute of `copy_file()` to a GN
// file path, supporting `@bazel2gn:path_overwrite:` on both the enclosing
// `src = ...` assignment and inner literals (e.g. in `select()`).
func copyFileSrcTransformer(owner *syntax.BinaryExpr) transformer {
	return func(expr syntax.Expr) (syntax.Expr, error) {
		lit, ok := unwrapParenExpr(expr).(*syntax.Literal)
		if !ok {
			return expr, nil
		}
		if overwritten, hasOverwrite := overwrittenPath(lit); hasOverwrite {
			lit.Raw = gnQuote(overwritten)
			return lit, nil
		}
		if unwrapParenExpr(owner.Y) == lit {
			if overwritten, hasOverwrite := overwrittenPathOnAny(owner, lit); hasOverwrite {
				lit.Raw = gnQuote(overwritten)
				return lit, nil
			}
		}
		return bazelFilePathsToGN(lit)
	}
}

// resolveCopyFileConsumers rewrites references to outputs of same-file
// un-skipped `copy_file()` targets in `compiled_action()` `srcs` and C/C++
// `srcs` / `hdrs` into their GN output paths and adds the `copy_file()`
// targets to GN `deps` (or `public_deps` for C/C++ library `hdrs`).
//
// Same-file `resource*()` and chained `copy_file()` consumers are handled in
// `resolveResourceTargets()`.
func resolveCopyFileConsumers(f *syntax.File) error {
	copyOuts := map[string]compiledActionOutputRecord{}
	for _, stmt := range f.Stmts {
		call, rule := ruleCall(stmt)
		if rule != copyFileRule {
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}
		if skip {
			continue
		}
		copyName, ok := callStringAttr(call, "name")
		if !ok || copyName == "" {
			continue
		}
		relOut, gnPath, err := copyFileOutPaths(call)
		if err != nil {
			continue
		}
		rec := compiledActionOutputRecord{
			actionName: copyName,
			gnPath:     gnPath,
		}
		copyOuts[relOut] = rec
		copyOuts[":"+relOut] = rec
		copyOuts[":"+copyName] = rec
	}

	if len(copyOuts) == 0 {
		return nil
	}

	for _, stmt := range f.Stmts {
		call, rule := ruleCall(stmt)
		if call == nil {
			continue
		}
		isCompiledAction := rule == compiledActionRule
		isCCLib := ccLibraryRulesWithPublicDeps[rule]
		isCCBin := ccBinaryAndSharedRules[rule]
		isIDKRejectAll := idkRulesRejectingCopyFileSrcsAndHdrs[rule]
		if !isCompiledAction && !isCCLib && !isCCBin && !isIDKRejectAll {
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return err
		}
		if skip {
			continue
		}

		var implDeps, publicDeps []string
		seenImpl := map[string]bool{}
		seenPublic := map[string]bool{}
		var idkRejectErr error
		addImplDep := func(actionName string) {
			dep := ":" + actionName
			if !seenImpl[dep] {
				seenImpl[dep] = true
				implDeps = append(implDeps, dep)
			}
		}
		addPublicDep := func(actionName string) {
			dep := ":" + actionName
			if !seenPublic[dep] {
				seenPublic[dep] = true
				publicDeps = append(publicDeps, dep)
			}
		}

		for _, arg := range call.Args {
			if skip, err := hasSkipAnnotation(arg); err != nil || skip {
				continue
			}
			attr, hasName := attrName(arg)
			if !hasName {
				continue
			}
			kv := arg.(*syntax.BinaryExpr)
			if _, hasRaw := overwrittenRaw(kv); hasRaw {
				continue
			}
			rejectIDKDep := func(actionName string) {
				if idkRejectErr == nil {
					idkRejectErr = fmt.Errorf(
						"%s cannot depend on copy_file target %q in %s because GN appends \"_sdk\" to its dependencies; use %s",
						rule, ":"+actionName, attr, skipAnnotation,
					)
				}
			}
			switch attr {
			case "srcs":
				if isIDKRejectAll {
					annotateGeneratedPathExpr(kv.Y, copyOuts, rejectIDKDep)
				} else {
					annotateGeneratedPathExpr(kv.Y, copyOuts, addImplDep)
				}
			case "hdrs":
				if isIDKRejectAll || idkPrebuiltRulesRejectingCopyFileHdrs[rule] {
					annotateGeneratedPathExpr(kv.Y, copyOuts, rejectIDKDep)
				} else if isCCLib {
					annotateGeneratedPathExpr(kv.Y, copyOuts, addPublicDep)
				}
			}
			if idkRejectErr != nil {
				return idkRejectErr
			}
		}

		if len(publicDeps) > 0 {
			if err := appendDepsToNamedAttr(call, "deps", publicDeps); err != nil {
				return err
			}
		}
		if len(implDeps) > 0 {
			if isCCLib {
				appendCCLibImplDeps(call, implDeps)
			} else {
				appendGeneratedDeps(call, implDeps)
			}
		}
	}
	return nil
}

// annotateGeneratedPathExpr attaches `# @bazel2gn:path_overwrite:<gnPath>` to
// literals matching `outs` while preserving `lit.Value` so downstream analyses
// (such as `compiledActionPaths` for `$(location ...)` in `args`) still see the
// original Bazel label.
func annotateGeneratedPathExpr(
	expr syntax.Expr,
	outs map[string]compiledActionOutputRecord,
	addDep func(string),
) {
	switch v := unwrapParenExpr(expr).(type) {
	case *syntax.Literal:
		if _, hasOverwrite := overwrittenPath(v); hasOverwrite {
			return
		}
		s, ok := v.Value.(string)
		if !ok {
			return
		}
		if rec, found := outs[s]; found {
			v.Raw = gnQuote(rec.gnPath)
			v.AllocComments()
			v.Comments().Suffix = append(v.Comments().Suffix, syntax.Comment{
				Text: pathOverwriteAnnotationPrefix + rec.gnPath,
			})
			addDep(rec.actionName)
		}
	case *syntax.ListExpr:
		for _, elem := range v.List {
			if skip, err := hasSkipAnnotation(elem); err != nil || skip {
				continue
			}
			annotateGeneratedPathExpr(elem, outs, addDep)
		}
	case *syntax.BinaryExpr:
		if v.Op == syntax.PLUS {
			annotateGeneratedPathExpr(v.X, outs, addDep)
			annotateGeneratedPathExpr(v.Y, outs, addDep)
		}
	case *syntax.CondExpr:
		annotateGeneratedPathExpr(v.True, outs, addDep)
		annotateGeneratedPathExpr(v.False, outs, addDep)
	case *syntax.CallExpr:
		if isSelectCall(v) && len(v.Args) >= 1 {
			if dict, ok := unwrapParenExpr(v.Args[0]).(*syntax.DictExpr); ok {
				for _, entry := range dict.List {
					if kv, ok := entry.(*syntax.DictEntry); ok {
						annotateGeneratedPathExpr(kv.Value, outs, addDep)
					}
				}
			}
		}
	}
}

// appendCCLibImplDeps adds `deps` labels to `implementation_deps` (which maps
// to GN `deps` on C++ library rules) when a list literal is present, or via
// `generatedDepsAttr` otherwise.
func appendCCLibImplDeps(call *syntax.CallExpr, deps []string) {
	for _, arg := range call.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			continue
		}
		attr, hasName := attrName(arg)
		if !hasName || attr != "implementation_deps" {
			continue
		}
		kv := arg.(*syntax.BinaryExpr)
		if _, hasRaw := overwrittenRaw(kv); hasRaw {
			break
		}
		if list, ok := unwrapParenExpr(kv.Y).(*syntax.ListExpr); ok {
			existing := map[string]bool{}
			for _, elem := range list.List {
				if s, err := stringLiteralValue(elem); err == nil {
					existing[s] = true
				}
			}
			for _, d := range deps {
				if !existing[d] {
					list.List = append(list.List, stringLiteral(d))
				}
			}
			return
		}
		break
	}
	// Fall back to `generatedDepsAttr` (mapped to GN `deps` and ordered after
	// any branching `implementation_deps` via `isAppendedDepsAttr`).
	call.Args = append(call.Args, attrExpr(generatedDepsAttr, &syntax.ListExpr{
		List: stringLiterals(deps),
	}))
}

// appendDepsToNamedAttr adds `deps` labels to the named Bazel attribute (e.g.
// `deps` on C++ library rules, which maps to GN `public_deps`).
func appendDepsToNamedAttr(call *syntax.CallExpr, targetAttr string, deps []string) error {
	for _, arg := range call.Args {
		if skip, err := hasSkipAnnotation(arg); err != nil || skip {
			continue
		}
		attr, hasName := attrName(arg)
		if !hasName || attr != targetAttr {
			continue
		}
		kv := arg.(*syntax.BinaryExpr)
		if _, hasRaw := overwrittenRaw(kv); hasRaw {
			return fmt.Errorf("cannot inject copy_file dependencies into %s when it uses %s; include them in the overwrite or use %s", targetAttr, rawOverwriteAnnotationPrefix, skipAnnotation)
		}
		if list, ok := unwrapParenExpr(kv.Y).(*syntax.ListExpr); ok {
			existing := map[string]bool{}
			for _, elem := range list.List {
				if s, err := stringLiteralValue(elem); err == nil {
					existing[s] = true
				}
			}
			for _, d := range deps {
				if !existing[d] {
					list.List = append(list.List, stringLiteral(d))
				}
			}
			return nil
		}
		kv.Y = &syntax.BinaryExpr{
			X:  kv.Y,
			Op: syntax.PLUS,
			Y:  &syntax.ListExpr{List: stringLiterals(deps)},
		}
		return nil
	}
	call.Args = append(call.Args, attrExpr(targetAttr, &syntax.ListExpr{
		List: stringLiterals(deps),
	}))
	return nil
}

func stringLiterals(vals []string) []syntax.Expr {
	out := make([]syntax.Expr, 0, len(vals))
	for _, v := range vals {
		out = append(out, stringLiteral(v))
	}
	return out
}
