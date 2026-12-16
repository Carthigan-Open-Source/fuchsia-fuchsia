// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"fmt"
	"strings"

	"go.starlark.net/syntax"
)

const powerConfigRule = "power_config"

// resolvePowerConfigSources rewrites `power_config()` `src` labels that name
// outputs of same-file `compiled_action()`, `dtb()`, or `write_file()` targets
// into `$target_gen_dir/...` or `$target_out_dir/...` paths and adds the
// generating targets to `deps`, like `resolveResourceTargets()` does for
// `resource()`.
//
// It returns an error when `src` names any other same-file target (e.g. a
// `genrule()`), since GN `value_file` must be a file path and bazel2gn can't
// tell which file that target generates.
func resolvePowerConfigSources(f *syntax.File) error {
	var powerConfigs []*syntax.CallExpr
	targetRules := map[string]string{}
	for _, stmt := range f.Stmts {
		call, ok := callOfStmt(stmt)
		if !ok {
			continue
		}
		fn, ok := call.Fn.(*syntax.Ident)
		if !ok {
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
			targetRules[name] = fn.Name
		}
		if fn.Name == powerConfigRule {
			powerConfigs = append(powerConfigs, call)
		}
	}
	if len(powerConfigs) == 0 {
		return nil
	}

	actionOuts, err := sameFileGeneratedOutputs(f)
	if err != nil {
		return err
	}

	for _, call := range powerConfigs {
		deps := newGeneratedDeps()
		for _, arg := range call.Args {
			if skip, err := hasSkipAnnotation(arg); err != nil || skip {
				continue
			}
			attr, hasName := attrName(arg)
			if !hasName || attr != "src" {
				continue
			}
			kv := arg.(*syntax.BinaryExpr)
			rewriteResourceSourceExpr(kv.Y, actionOuts, deps.add)
			if err := checkPowerConfigSrc(call, kv.Y, targetRules); err != nil {
				return err
			}
		}
		if len(deps.labels) > 0 {
			appendGeneratedDeps(call, deps.labels)
		}
	}
	return nil
}

// checkPowerConfigSrc returns an error if the (already rewritten) `src`
// expression of a `power_config()` still names a same-file target.
func checkPowerConfigSrc(call *syntax.CallExpr, expr syntax.Expr, targetRules map[string]string) error {
	lit, ok := unwrapParenExpr(expr).(*syntax.Literal)
	if !ok {
		return nil
	}
	if _, hasOverwrite := overwrittenPath(lit); hasOverwrite {
		return nil
	}
	src, ok := lit.Value.(string)
	if !ok || strings.HasPrefix(src, "$") || strings.HasPrefix(src, "//") || strings.HasPrefix(src, "@") {
		return nil
	}
	name := strings.TrimPrefix(src, ":")
	rule, ok := targetRules[name]
	if !ok {
		return nil
	}
	pcName, _ := callStringAttr(call, "name")
	return fmt.Errorf(
		"power_config(%q): `src` %q names same-file %s() target %q, which bazel2gn can't convert to a GN `value_file` path; "+
			"use a checked-in file, an output of a same-file compiled_action() or write_file(), or # @bazel2gn:skip and write the GN copy by hand",
		pcName, src, rule, name)
}
