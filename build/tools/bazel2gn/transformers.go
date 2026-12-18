// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"fmt"
	"os"
	"slices"
	"strings"

	"go.starlark.net/syntax"
)

// transformer is a function type that can be used by `exprToGN` to apply
// special transformations to expression nodes before conversion.
//
// This is useful for rewriting certain string values, recording values during
// traversal, or even restructuring the syntax tree.
type transformer func(syntax.Expr) (syntax.Expr, error)

// bazelVisibilityToGN converts Bazel visibility values [0] to GN [1].
//
// NOTE: Bazel visibility is based on package groups [2], while GN visibility is
// based on target. However it should be possible to create matching groups in
// GN for the exact same visibility control in the most granular cases.
//
// [0] https://bazel.build/concepts/visibility#visibility-specifications
// [1] https://gn.googlesource.com/gn/+/main/docs/reference.md#var_visibility
// [2] https://bazel.build/reference/be/functions#package_group
func bazelVisibilityToGN(expr syntax.Expr) (syntax.Expr, error) {
	lit, ok := expr.(*syntax.Literal)
	if !ok {
		return expr, nil
	}
	if raw, ok := overwrittenRaw(lit); ok {
		lit.Raw = raw
		return lit, nil
	}
	switch {
	case lit.Raw == `"//visibility:public"`:
		lit.Raw = `"*"`
	case lit.Raw == `"//visibility:private"`:
		lit.Raw = `":*"`
	case lit.Raw == `":__subpackages__"`:
		// The suffix match below would result in `"/*"`, which is equivalent to
		// public, so we must handle this case explicitly.
		lit.Raw = `"./*"`
	case lit.Raw == `"//:__subpackages__"`:
		// The suffix match below would result in `"///*"` so we must handle this case explicitly.
		lit.Raw = `"//*"`
	case strings.HasSuffix(lit.Raw, `:__pkg__"`):
		lit.Raw = strings.ReplaceAll(lit.Raw, `:__pkg__"`, `:*"`)
	case strings.HasSuffix(lit.Raw, `:__subpackages__"`):
		lit.Raw = strings.ReplaceAll(lit.Raw, `:__subpackages__"`, `/*"`)
	default:
		// This is a Bazel visibility on a package group, it should stay unchanged.
		// In GN there should be a target matching the path of this package group.
	}
	return lit, nil
}

// bazelCOptToGNConfig converts Bazel copts values to GN configs.
func bazelCOptToGNConfig(expr syntax.Expr) (syntax.Expr, error) {
	lit, ok := expr.(*syntax.Literal)
	if !ok {
		return expr, nil
	}
	coptWithoutQuotes := lit.Raw[1 : len(lit.Raw)-1]
	config, ok := coptToConfig[coptWithoutQuotes]
	if !ok {
		return nil, fmt.Errorf("unexpected copt %s", coptWithoutQuotes)
	}
	lit.Raw = fmt.Sprintf(`"%s"`, config)
	return lit, nil
}

// bazelDepToGN converts Bazel dependency paths to GN ones.
//
// This function is expected to encapsulate information specific to the Fuchsia
// build system. Ideally the problem solved here should be solved in the build
// system (e.g. move location of build files), so this tool packs less surprises.
func bazelDepToGN(expr syntax.Expr) (syntax.Expr, error) {
	lit, ok := expr.(*syntax.Literal)
	if !ok {
		return expr, nil
	}

	if dep, ok := overwrittenPath(lit); ok {
		lit.Raw = fmt.Sprintf(`"%s"`, dep)
		return lit, nil
	}

	rawDep := strings.Trim(lit.Raw, `"`)
	if gnDep, ok := thirdPartyBazelRepos[rawDep]; ok {
		lit.Raw = fmt.Sprintf(`"%s"`, gnDep)
		return lit, nil
	}

	if strings.HasPrefix(rawDep, "@") {
		fmt.Fprintf(os.Stderr, "WARNING: unable to translate Bazel label %s to GN\n", rawDep)
		lit.Raw = fmt.Sprintf(`"%s" # BAZEL2GN_WARNING: Unknown Bazel repository name`, rawDep)
		return lit, nil
	}

	lit.Raw = thirdPartyRustCrateVendoredRE.ReplaceAllString(
		lit.Raw,
		`"//third_party/rust_crates:`,
	)

	// Preserve version-agnostic ICU crate aliases (`//third_party/rust_crates/compat/icu:<crate>`),
	// which have identical labels in `//third_party/rust_crates/compat/icu/BUILD.gn`.
	if !strings.HasPrefix(rawDep, "//third_party/rust_crates/compat/icu:") {
		lit.Raw = thirdPartyRustCrateModifiedRE.ReplaceAllString(
			lit.Raw,
			`"//third_party/rust_crates:$1`,
		)
	}

	// Replace matching Go third-party dependencies with aggregate dependencies.
	//
	// For example:
	//
	//   "//third_party/golibs:golang.org/x/crypto/ssh" -> "//third_party/golibs:golang.org/x/crypto"
	//   "//third_party/golibs:google.golang.org/protobuf/encoding/protojson" -> "//third_party/golibs:google.golang.org/protobuf"
	//
	// Note this can result in duplicate deps in GN, which should be fixed in
	// later steps in `bazel2gn` by `gn format`.
	for _, dep := range goThirdPartyAggregateDeps {
		if strings.HasPrefix(lit.Raw, fmt.Sprintf(`"%s/`, dep)) {
			lit.Raw = fmt.Sprintf(`"%s"`, dep)
			break
		}
	}

	return lit, nil
}

// overwrittenPath returns the path overwritten by comments, if any.
//
// It returns the path and true if the path is overwritten, otherwise it returns
// an empty string and false.
func overwrittenPath(lit *syntax.Literal) (string, bool) {
	comments := lit.Comments()
	if comments != nil {
		for _, c := range comments.Suffix {
			if strings.HasPrefix(c.Text, pathOverwriteAnnotationPrefix) {
				return strings.TrimSpace(c.Text[len(pathOverwriteAnnotationPrefix):]), true
			}
		}
	}
	return "", false
}

// overwrittenRaw returns the raw expression overwritten by comments, if any.
//
// It returns the raw expression and true if it is overwritten, otherwise it returns
// an empty string and false.
func overwrittenRaw(node syntax.Node) (string, bool) {
	comments := node.Comments()
	if comments != nil {
		for _, c := range comments.Suffix {
			if strings.HasPrefix(c.Text, rawOverwriteAnnotationPrefix) {
				return strings.TrimSpace(c.Text[len(rawOverwriteAnnotationPrefix):]), true
			}
		}
	}
	return "", false
}

// overwrittenValue returns the value overwritten by comments, if any.
//
// It returns the value and true if the value is overwritten, otherwise it returns
// an empty string and false.
func overwrittenValue(entry *syntax.DictEntry) (string, bool) {
	if comments := entry.Comments(); comments != nil {
		for _, c := range comments.Suffix {
			if strings.HasPrefix(c.Text, valueOverwriteAnnotationPrefix) {
				return strings.TrimSpace(c.Text[len(valueOverwriteAnnotationPrefix):]), true
			}
		}
	}
	return "", false
}

// bazelExpectationsToGN converts a Bazel `expectations` attribute value to GN,
// treating `.json5` labels as file paths and other labels as target
// dependencies.
func bazelExpectationsToGN(expr syntax.Expr) (syntax.Expr, error) {
	lit, ok := expr.(*syntax.Literal)
	if !ok {
		return expr, nil
	}
	label, ok := lit.Value.(string)
	if !ok {
		return nil, fmt.Errorf("expected string literal for expectations, got %s", lit.Raw)
	}
	if strings.HasSuffix(label, ".json5") {
		return bazelFilePathsToGN(expr)
	}
	return bazelDepToGN(expr)
}

// bazelFilePathsToGN converts Bazel file paths to GN file paths, handling
// overwritten paths.
func bazelFilePathsToGN(expr syntax.Expr) (syntax.Expr, error) {
	lit, ok := expr.(*syntax.Literal)
	if !ok {
		return expr, nil
	}
	if path, ok := overwrittenPath(lit); ok {
		lit.Raw = fmt.Sprintf(`"%s"`, path)
		return lit, nil
	}
	label, ok := lit.Value.(string)
	if !ok {
		return nil, fmt.Errorf("expected string literal in file path list, got %s", lit.Raw)
	}
	gnPath, err := bazelFileLabelToGNPath(label)
	if err != nil {
		return nil, err
	}
	lit.Raw = gnQuote(gnPath)
	return lit, nil
}

// bazelCmlIncludesToGN converts Bazel CML shard labels and file paths (in
// `expect_includes`) to GN `.cml` file paths.
func bazelCmlIncludesToGN(expr syntax.Expr) (syntax.Expr, error) {
	return bazelManifestPathToGN(expr, "expect_includes `includes`", false)
}

// bazelCmcMergeSrcsToGN converts Bazel `cmc_merge()` `srcs` entries to GN
// `.cml` or `.json` file paths.
func bazelCmcMergeSrcsToGN(expr syntax.Expr) (syntax.Expr, error) {
	return bazelManifestPathToGN(expr, "cmc_merge `srcs`", true)
}

// bazelManifestToGN converts the `manifest` attribute of
// `fx_component_manifest()` or `fx_compiled_manifest()` to a GN `.cml` path.
func bazelManifestToGN(bazelRule string) transformer {
	return func(expr syntax.Expr) (syntax.Expr, error) {
		return bazelManifestPathToGN(expr, bazelRule+" `manifest`", false)
	}
}

// bazelManifestPathToGN converts a Bazel `.cml` (or `.json` when `allowJSON` is
// true) file label or `.shard` `cml_shard` target label to a GN file path.
func bazelManifestPathToGN(expr syntax.Expr, context string, allowJSON bool) (syntax.Expr, error) {
	lit, ok := expr.(*syntax.Literal)
	if !ok {
		return expr, nil
	}
	if path, ok := overwrittenPath(lit); ok {
		lit.Raw = fmt.Sprintf(`"%s"`, path)
		return lit, nil
	}
	label, ok := lit.Value.(string)
	if !ok {
		return nil, fmt.Errorf("expected string literal in %s, got %s", context, lit.Raw)
	}
	gnPath, err := bazelFileLabelToGNPath(label)
	if err != nil {
		return nil, err
	}
	if strings.HasSuffix(gnPath, ".shard") {
		gnPath += ".cml"
	} else if !strings.HasSuffix(gnPath, ".cml") && !(allowJSON && strings.HasSuffix(gnPath, ".json")) {
		if allowJSON {
			return nil, fmt.Errorf("expected %s entry to end in \".cml\", \".json\", or \".shard\", got %q", context, label)
		}
		return nil, fmt.Errorf("expected %s to end in \".cml\" or \".shard\", got %q", context, label)
	}
	lit.Raw = gnQuote(gnPath)
	return lit, nil
}

// bazelLdflagsToGN converts Bazel ldflags to GN, supporting overwrites.
func bazelLdflagsToGN(expr syntax.Expr) (syntax.Expr, error) {
	lit, ok := expr.(*syntax.Literal)
	if !ok {
		return expr, nil
	}
	if flag, ok := overwrittenRaw(lit); ok {
		lit.Raw = flag
		return lit, nil
	}
	if _, ok := overwrittenPath(lit); ok {
		// TODO(https://fxbug.dev/543568916): Replace with a general solution for unhandled annotations.
		return nil, fmt.Errorf("use %q instead of %q to overwrite `ldflags`",
			rawOverwriteAnnotationPrefix, pathOverwriteAnnotationPrefix)
	}
	return lit, nil
}

// listifiedAnnotation is a comment annotation we add to expressions after we
// convert them to a list. This prevents subsequent transformations from
// wrapping the already-listified value in another layer of list.
const listifiedAnnotation = "# @bazel2gn:listified"

func addListifiedAnnotation(expr syntax.Expr) {
	expr.AllocComments()
	comments := expr.Comments()
	comments.Before = append(comments.Before, syntax.Comment{Text: listifiedAnnotation})
}

func bazelExprToGNList(expr syntax.Expr) (syntax.Expr, error) {
	expr = unwrapParenExpr(expr)
	if hasBranching(expr) {
		return expr, nil
	}
	if comments := expr.Comments(); comments != nil {
		for _, c := range comments.Before {
			if c.Text == listifiedAnnotation {
				return expr, nil
			}
		}
	}

	addListifiedAnnotation(expr)

	list := syntax.ListExpr{List: []syntax.Expr{expr}}
	addListifiedAnnotation(&list)

	return &list, nil
}

// expandPackageListVars replaces the Bazel list constants in
// `bazelPackageListVarsToGNDeps` with lists of their GN dependencies, and
// merges concatenated list literals into one list, so that
// `[":a"] + DRIVER_TEST_REALM_COMPONENTS` becomes
// `[":a", "//sdk/lib/driver_test_realm"]`. When `DRIVER_TEST_REALM_COMPONENTS`
// or `DRIVER_TEST_REALM_COMPONENTS_NO_DRIVER_MANAGER` is present in the same
// expression, `DRIVER_TEST_REALM_RESOURCES` is elided because both GN groups
// already include `//src/devices/bin/driver_manager:driver_shared_libraries`.
// Other expressions are returned unchanged.
func expandPackageListVars(expr syntax.Expr) syntax.Expr {
	omitDTRResources := exprHasAnyIdent(
		expr,
		"DRIVER_TEST_REALM_COMPONENTS",
		"DRIVER_TEST_REALM_COMPONENTS_NO_DRIVER_MANAGER",
	)
	return expandPackageListVarsInner(expr, omitDTRResources)
}

func exprHasAnyIdent(expr syntax.Expr, names ...string) bool {
	switch v := unwrapParenExpr(expr).(type) {
	case *syntax.Ident:
		return slices.Contains(names, v.Name)
	case *syntax.BinaryExpr:
		if v.Op != syntax.PLUS {
			return false
		}
		return exprHasAnyIdent(v.X, names...) || exprHasAnyIdent(v.Y, names...)
	default:
		return false
	}
}

func expandPackageListVarsInner(expr syntax.Expr, omitDTRResources bool) syntax.Expr {
	switch v := unwrapParenExpr(expr).(type) {
	case *syntax.Ident:
		if omitDTRResources && v.Name == "DRIVER_TEST_REALM_RESOURCES" {
			return &syntax.ListExpr{}
		}
		gnDeps, ok := bazelPackageListVarsToGNDeps[v.Name]
		if !ok {
			return expr
		}
		return &syntax.ListExpr{List: stringLiterals(gnDeps)}
	case *syntax.BinaryExpr:
		if v.Op != syntax.PLUS {
			return expr
		}
		lhs := expandPackageListVarsInner(v.X, omitDTRResources)
		rhs := expandPackageListVarsInner(v.Y, omitDTRResources)
		if isEmptyListExpr(lhs) {
			return rhs
		}
		if isEmptyListExpr(rhs) {
			return lhs
		}
		return concatListExpr(lhs, rhs)
	default:
		return expr
	}
}
