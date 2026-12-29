// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"fmt"
	"regexp"
	"strings"

	"go.starlark.net/syntax"
)

// sharedLibFileNameRe splits a shared library file name into the part before
// `.so` and the extension starting at `so` (e.g. `libfoo.so.1` into `libfoo`
// and `so.1`).
var sharedLibFileNameRe = regexp.MustCompile(`^(.+?)\.(so(?:\..+)?)$`)

// fxCcSharedLibraryOutputNameToGN returns the GN statements that make the GN
// template converted from `bazelRule` (`fx_cc_shared_library()` or
// `fx_cc_shared_library_zx()`) produce the same file name as Bazel.
//
// Bazel names the output `shared_lib_name` when it's set. Otherwise it uses
// `name` if it ends with `.so` or contains `.so.`, and `lib<name>.so` if not.
// See `get_shared_library_name_and_soname()` in
// //build/bazel/rules/cc/private:shared_library_name.bzl.
//
// GN names the output `<output_prefix><output_name>.<output_extension>`, where
// `output_name` defaults to the target name, `output_extension` defaults to
// `so`, and the `lib` output prefix is only added when `output_name` doesn't
// already start with it (unless `output_prefix_override = true`).
func fxCcSharedLibraryOutputNameToGN(bazelRule string, nameExpr, sharedLibNameExpr syntax.Expr, rawAttrs []string) ([]string, error) {
	name, err := stringLiteralValue(nameExpr)
	if err != nil {
		return nil, fmt.Errorf("name of %s must be a string literal: %v", bazelRule, err)
	}
	if strings.Contains(name, "/") {
		return nil, fmt.Errorf("%s name %q must not contain a subdirectory, GN target names can't", bazelRule, name)
	}

	var fileName string
	if sharedLibNameExpr != nil {
		if hasRawOutputNameAttr(rawAttrs) {
			return nil, fmt.Errorf("%s sets both shared_lib_name and a `# @bazel2gn:raw_attribute:output_name` annotation; remove the annotation", bazelRule)
		}
		fileName, err = stringLiteralValue(sharedLibNameExpr)
		if err != nil {
			return nil, fmt.Errorf("shared_lib_name of %s must be a string literal: %v", bazelRule, err)
		}
		if strings.Contains(fileName, "/") {
			return nil, fmt.Errorf("shared_lib_name %q of %s must not contain a subdirectory", fileName, bazelRule)
		}
	} else {
		if hasRawOutputNameAttr(rawAttrs) {
			// The annotation sets the GN output name explicitly.
			return nil, nil
		}
		if strings.HasSuffix(name, ".so") || strings.Contains(name, ".so.") {
			fileName = name
		} else {
			fileName = "lib" + name + ".so"
		}
	}

	m := sharedLibFileNameRe.FindStringSubmatch(fileName)
	if m == nil {
		return nil, fmt.Errorf("output file name %q of %s must end with `.so` or contain `.so.`", fileName, bazelRule)
	}
	stem, ext := m[1], m[2]

	var ret []string
	if strings.HasPrefix(stem, "lib") {
		if strings.HasPrefix(stem, "liblib") {
			if sharedLibNameExpr == nil && strings.HasPrefix(name, "lib") && !strings.HasSuffix(name, ".so") && !strings.Contains(name, ".so.") {
				return nil, fmt.Errorf("%s target %q without shared_lib_name would produce %q in Bazel; rename the target or set shared_lib_name", bazelRule, name, fileName)
			}
			// TODO(https://fxbug.dev/594384558): GN `_fuchsia_shared_library`
			// strips only one leading `lib` and passes `lib...` to GN, which
			// fails to build `liblib*.so`.
			return nil, fmt.Errorf("%s output file name %q starting with \"liblib\" is not supported by GN shared_library() (https://fxbug.dev/594384558)", bazelRule, fileName)
		}
		gnDefaultStem := name
		if !strings.HasPrefix(name, "lib") {
			gnDefaultStem = "lib" + name
		}
		if stem != gnDefaultStem {
			ret = append(ret, fmt.Sprintf("output_name = %s", gnQuote(stem)))
		}
	} else {
		if stem != name {
			ret = append(ret, fmt.Sprintf("output_name = %s", gnQuote(stem)))
		}
		ret = append(ret, "output_prefix_override = true")
	}
	if ext != "so" {
		ret = append(ret, fmt.Sprintf("output_extension = %s", gnQuote(ext)))
	}
	return ret, nil
}

// fxCcSharedLibraryFileName returns the output shared library file name
// produced by an `fx_cc_shared_library()` target and its converted GN
// `shared_library()` target.
func fxCcSharedLibraryFileName(name string, call *syntax.CallExpr, rawOut string, hasRawOut bool) string {
	if sn, ok := unskippedCallStringAttr(call, "shared_lib_name"); ok && sn != "" {
		return sn
	}
	if hasRawOut {
		if strings.HasPrefix(rawOut, "lib") {
			return rawOut + ".so"
		}
		return "lib" + rawOut + ".so"
	}
	if strings.HasSuffix(name, ".so") || strings.Contains(name, ".so.") {
		return name
	}
	return "lib" + name + ".so"
}

// fxCcSharedLibraryVersionScriptToGN returns the GN `inputs` and `ldflags`
// statements corresponding to `version_script` on `fx_cc_shared_library()` or
// `fx_cc_shared_library_zx()`.
//
// When `hasUserLinkFlags` is true, `ldflags` uses `+=` so it appends to the
// `ldflags` emitted for `user_link_flags` (the caller must initialize
// `ldflags = []` beforehand if `user_link_flags` does not unconditionally do
// so).
func fxCcSharedLibraryVersionScriptToGN(bazelRule string, versionScriptArg *syntax.BinaryExpr, hasUserLinkFlags bool, rawAttrs []string) ([]string, error) {
	expr := unwrapParenExpr(versionScriptArg.Y)
	if _, ok := overwrittenRawOnAny(versionScriptArg, expr); ok {
		return nil, fmt.Errorf("%q is not supported on version_script of %s", rawOverwriteAnnotationPrefix, bazelRule)
	}
	if _, ok := overwrittenPathOnAny(versionScriptArg, expr); ok {
		return nil, fmt.Errorf("%q is not supported on version_script of %s", pathOverwriteAnnotationPrefix, bazelRule)
	}
	if isNoneIdent(expr) {
		return nil, nil
	}
	rawLabel, err := stringLiteralValue(versionScriptArg.Y)
	if err != nil {
		return nil, fmt.Errorf("version_script of %s must be a string literal: %v", bazelRule, err)
	}
	if rawLabel == "" {
		return nil, fmt.Errorf("version_script of %s must not be empty", bazelRule)
	}
	if rawAttrsAssign(rawAttrs, "inputs") {
		return nil, fmt.Errorf("%s sets both version_script and a `# @bazel2gn:raw_attribute:inputs` annotation; use `inputs +=` or remove the annotation", bazelRule)
	}
	if rawAttrsAssign(rawAttrs, "ldflags") {
		return nil, fmt.Errorf("%s sets both version_script and a `# @bazel2gn:raw_attribute:ldflags` annotation; use `ldflags +=` or remove the annotation", bazelRule)
	}
	gnPath, err := bazelFileLabelToGNPath(rawLabel)
	if err != nil {
		return nil, fmt.Errorf("converting version_script of %s: %v", bazelRule, err)
	}
	quoted := gnQuote(gnPath)
	ldflagsOp := "="
	if hasUserLinkFlags {
		ldflagsOp = "+="
	}
	return []string{
		fmt.Sprintf("inputs = [ %s ]", quoted),
		fmt.Sprintf(`ldflags %s [ "-Wl,--version-script=" + rebase_path(%s, root_build_dir) ]`, ldflagsOp, quoted),
	}, nil
}
