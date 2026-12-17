// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"fmt"
	"path"
	"slices"
	"strings"

	"go.starlark.net/syntax"
)

const (
	// hostTestDataFilesRule is the rule from
	// //build/bazel/rules/host_tests:host_test_data.bzl, converted to GN
	// `host_test_data()` (defined in //build/testing/host_test_data.gni).
	hostTestDataFilesRule = "host_test_data_files"

	// hostTestDataMapRule is the rule from
	// //build/bazel/rules/host_tests:host_test_data.bzl, converted to GN
	// `host_test_data()` (or private `host_test_data()` subtargets grouped by
	// a `group()` when entries span multiple directories or rename files).
	hostTestDataMapRule = "host_test_data_map"

	// Internal keyword argument attached by `resolveResourceTargets` mapping
	// rewritten `$target_gen_dir/...` source paths to their generating target
	// label (`:<name>`). `$` is invalid in Starlark identifiers, so user
	// `BUILD.bazel` files can never pass it.
	internalGenSourceDepsAttr = "$generated_source_deps"
)

// validateHostTestDataSources rejects `host_test_data_files()` `srcs` and
// `host_test_data_map()` `files_map` values that name another target or
// declared output file in the same `BUILD.bazel` file which was not rewritten
// by `resolveResourceTargets()`.
//
// Otherwise GN would interpret the label as a checked-in source file in the
// package, which does not exist, and omit the generating target from `deps`.
func validateHostTestDataSources(f *syntax.File) error {
	type targetEntry struct {
		stmt syntax.Stmt
		call *syntax.CallExpr
		rule string
	}
	var targets []targetEntry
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
			if attr != "out" && attr != "outs" && !(rule == gzipRule && attr == "output") {
				continue
			}
			for _, out := range stringLiteralsOf(arg.(*syntax.BinaryExpr).Y) {
				generatedBy[path.Clean(out)] = name
			}
		}
		if rule != hostTestDataFilesRule && rule != hostTestDataMapRule {
			continue
		}
		skip, err := hasSkipAnnotation(stmt)
		if err != nil {
			return stmtError(stmt, err)
		}
		if !skip {
			targets = append(targets, targetEntry{stmt: stmt, call: call, rule: rule})
		}
	}

	checkLit := func(rule, targetName, attr string, lit *syntax.Literal) error {
		if _, hasOverwrite := overwrittenPath(lit); hasOverwrite {
			return nil
		}
		s, ok := lit.Value.(string)
		if !ok || s == "" {
			return nil
		}
		if strings.HasPrefix(s, "$") ||
			strings.HasPrefix(s, "//") || strings.HasPrefix(s, "@") {
			return nil
		}
		trimmed := strings.TrimPrefix(s, ":")
		if otherRule, ok := targetRules[trimmed]; ok {
			return fmt.Errorf(
				"%s %q: %s entry %q names the %s() target %q of the same file, not a source file; use # @bazel2gn:skip and write the GN copy by hand",
				rule, targetName, attr, s, otherRule, trimmed)
		}
		if genTarget, ok := generatedBy[path.Clean(trimmed)]; ok {
			return fmt.Errorf(
				"%s %q: %s entry %q is an output of the target %q of the same file, not a source file; use # @bazel2gn:skip and write the GN copy by hand",
				rule, targetName, attr, s, genTarget)
		}
		return nil
	}

	for _, t := range targets {
		name, _ := callStringAttr(t.call, "name")
		for _, arg := range t.call.Args {
			if skip, err := hasSkipAnnotation(arg); err != nil {
				return stmtError(t.stmt, err)
			} else if skip {
				continue
			}
			attr, ok := attrName(arg)
			if !ok {
				continue
			}
			kv := arg.(*syntax.BinaryExpr)
			if _, hasRaw := overwrittenRaw(kv); hasRaw {
				continue
			}
			switch {
			case t.rule == hostTestDataFilesRule && attr == "srcs":
				if err := walkStarlarkLiterals(kv.Y, func(lit *syntax.Literal) error {
					return checkLit(t.rule, name, "srcs", lit)
				}); err != nil {
					return stmtError(t.stmt, err)
				}
			case t.rule == hostTestDataMapRule && attr == "files_map":
				dict, ok := unwrapParenExpr(kv.Y).(*syntax.DictExpr)
				if !ok {
					continue
				}
				for _, entry := range dict.List {
					if skip, err := hasSkipAnnotation(entry); err != nil {
						return stmtError(t.stmt, err)
					} else if skip {
						continue
					}
					de, ok := entry.(*syntax.DictEntry)
					if !ok {
						continue
					}
					if _, hasOverwrite := overwrittenValue(de); hasOverwrite {
						continue
					}
					if _, hasPathOverwrite := overwrittenPathOnAny(de, de.Value, unwrapParenExpr(de.Value)); hasPathOverwrite {
						continue
					}
					if lit, ok := unwrapParenExpr(de.Value).(*syntax.Literal); ok {
						if err := checkLit(t.rule, name, "files_map", lit); err != nil {
							return stmtError(t.stmt, err)
						}
					}
				}
			}
		}
	}
	return nil
}

// walkStarlarkLiterals visits every non-skipped `*syntax.Literal` inside a
// Starlark list, `+` concatenation, conditional, or `select()` expression.
func walkStarlarkLiterals(expr syntax.Expr, visit func(*syntax.Literal) error) error {
	switch v := unwrapParenExpr(expr).(type) {
	case *syntax.Literal:
		return visit(v)
	case *syntax.ListExpr:
		for _, elem := range v.List {
			if skip, err := hasSkipAnnotation(elem); err != nil {
				return err
			} else if skip {
				continue
			}
			if err := walkStarlarkLiterals(elem, visit); err != nil {
				return err
			}
		}
	case *syntax.BinaryExpr:
		if v.Op == syntax.PLUS {
			if err := walkStarlarkLiterals(v.X, visit); err != nil {
				return err
			}
			return walkStarlarkLiterals(v.Y, visit)
		}
	case *syntax.CondExpr:
		if err := walkStarlarkLiterals(v.True, visit); err != nil {
			return err
		}
		return walkStarlarkLiterals(v.False, visit)
	case *syntax.CallExpr:
		if isSelectCall(v) && len(v.Args) == 1 {
			if dict, ok := unwrapParenExpr(v.Args[0]).(*syntax.DictExpr); ok {
				for _, entry := range dict.List {
					if kv, ok := entry.(*syntax.DictEntry); ok {
						if err := walkStarlarkLiterals(kv.Value, visit); err != nil {
							return err
						}
					}
				}
			}
		}
	}
	return nil
}

func normalizeHostTestDataRelDir(raw, rule, name, attr string) (string, error) {
	if raw == "" {
		return "", nil
	}
	if strings.HasPrefix(raw, "/") {
		return "", fmt.Errorf("%s %q %s must be a relative path, got %q", rule, name, attr, raw)
	}
	trimmed := strings.TrimRight(raw, "/")
	if trimmed == "" {
		return "", nil
	}
	for _, seg := range strings.Split(trimmed, "/") {
		if seg == "" || seg == "." || seg == ".." {
			return "", fmt.Errorf("%s %q %s contains invalid path segment %q: %q", rule, name, attr, seg, raw)
		}
	}
	return trimmed, nil
}

func normalizeHostTestDataDestFile(raw, rule, name string) (string, error) {
	if raw == "" {
		return "", fmt.Errorf("%s %q files_map destination path must not be empty", rule, name)
	}
	if strings.HasPrefix(raw, "/") || strings.HasSuffix(raw, "/") {
		return "", fmt.Errorf("%s %q files_map destination path must be a relative file path, got %q", rule, name, raw)
	}
	for _, seg := range strings.Split(raw, "/") {
		if seg == "" || seg == "." || seg == ".." {
			return "", fmt.Errorf("%s %q files_map destination path contains invalid path segment %q: %q", rule, name, seg, raw)
		}
	}
	return raw, nil
}

func parseBoolLiteral(expr syntax.Expr) (bool, error) {
	ident, ok := unwrapParenExpr(expr).(*syntax.Ident)
	if !ok || (ident.Name != "True" && ident.Name != "False") {
		return false, fmt.Errorf("expected True or False, got %T", expr)
	}
	return ident.Name == "True", nil
}

func parseGenSourceDeps(expr syntax.Expr) map[string]string {
	out := map[string]string{}
	dict, ok := unwrapParenExpr(expr).(*syntax.DictExpr)
	if !ok {
		return out
	}
	for _, entry := range dict.List {
		kv, ok := entry.(*syntax.DictEntry)
		if !ok {
			continue
		}
		k, err1 := stringLiteralValue(kv.Key)
		v, err2 := stringLiteralValue(kv.Value)
		if err1 == nil && err2 == nil {
			out[k] = v
		}
	}
	return out
}

func ensureHostCondition(wrappingConditions []string) []string {
	if !slices.Contains(wrappingConditions, "is_host") {
		wrappingConditions = append(wrappingConditions, "is_host")
	}
	return wrappingConditions
}

func hasGeneratedPathInExpr(expr syntax.Expr) (hasGen, hasOut bool, err error) {
	err = walkStarlarkLiterals(expr, func(lit *syntax.Literal) error {
		s, ok := lit.Value.(string)
		if !ok {
			return nil
		}
		if overwritten, hasOverwrite := overwrittenPath(lit); hasOverwrite {
			s = overwritten
		}
		if strings.HasPrefix(s, "$target_gen_dir/") {
			hasGen = true
		} else if strings.HasPrefix(s, "$") {
			hasOut = true
		}
		return nil
	})
	return hasGen, hasOut, err
}

func validatePackageLocalSrcsExpr(expr syntax.Expr, rule, name, pkgPath string, hasPkgPath bool) error {
	return walkStarlarkLiterals(expr, func(lit *syntax.Literal) error {
		if _, hasOverwrite := overwrittenPath(lit); hasOverwrite {
			return nil
		}
		s, ok := lit.Value.(string)
		if !ok {
			return nil
		}
		if strings.HasPrefix(s, "$") {
			return nil
		}
		if strings.HasPrefix(s, "@") {
			return fmt.Errorf("%s %q source %q is from an external repository; use default basename flattening or host_test_data_map()", rule, name, s)
		}
		if strings.HasPrefix(s, "//") {
			pkg, file, ok := strings.Cut(s[2:], ":")
			if !ok {
				return fmt.Errorf("%s %q expected a label of a file in the form //path/to:file, got %q", rule, name, s)
			}
			if !hasPkgPath || pkg != pkgPath {
				return fmt.Errorf("%s %q source %q is outside package; use default basename flattening, preserve_repo_relative_paths = True, or host_test_data_map()", rule, name, s)
			}
			if _, err := normalizeHostTestDataDestFile(file, rule, name); err != nil {
				return fmt.Errorf("%s %q invalid source path %q", rule, name, s)
			}
			return nil
		}
		rel := strings.TrimPrefix(s, ":")
		cleaned := path.Clean(rel)
		if cleaned == "." || cleaned == ".." || path.IsAbs(cleaned) || strings.HasPrefix(cleaned, "../") {
			return fmt.Errorf("%s %q source %q must be a path inside the package", rule, name, s)
		}
		return nil
	})
}

func resolveHostTestDataSrc(lit *syntax.Literal, rule, name, pkgPath string, hasPkgPath, repoRel bool) (gnSrc, relPath string, err error) {
	raw, ok := lit.Value.(string)
	if !ok {
		return "", "", fmt.Errorf("expected string literal, got %s", lit.Raw)
	}
	overwritten, hasOverwrite := overwrittenPath(lit)
	checkPath := raw
	if hasOverwrite {
		checkPath = overwritten
	}
	if strings.HasPrefix(checkPath, "$") && !strings.HasPrefix(checkPath, "$target_gen_dir/") {
		return "", "", fmt.Errorf("%s %q does not support generated output %q outside $target_gen_dir in this mode; use default basename flattening or host_test_data_map()", rule, name, checkPath)
	}
	if strings.HasPrefix(raw, "$") && !strings.HasPrefix(raw, "$target_gen_dir/") {
		return "", "", fmt.Errorf("%s %q does not support generated output %q outside $target_gen_dir in this mode; use default basename flattening or host_test_data_map()", rule, name, raw)
	}
	if !hasOverwrite && strings.HasPrefix(raw, "@") {
		return "", "", fmt.Errorf("%s %q source %q is from an external repository; use default basename flattening or host_test_data_map()", rule, name, raw)
	}

	if hasOverwrite {
		gnSrc = overwritten
	} else if strings.HasPrefix(raw, "$target_gen_dir/") {
		gnSrc = raw
	} else {
		gnSrc, err = bazelFileLabelToGNPath(raw)
		if err != nil {
			return "", "", err
		}
	}

	switch {
	case strings.HasPrefix(checkPath, "$target_gen_dir/"):
		pkgRel := strings.TrimPrefix(checkPath, "$target_gen_dir/")
		if repoRel {
			if !hasPkgPath {
				return "", "", fmt.Errorf("%s %q with preserve_repo_relative_paths = True and generated source %q requires package path context", rule, name, checkPath)
			}
			if pkgPath != "" {
				relPath = pkgPath + "/" + pkgRel
			} else {
				relPath = pkgRel
			}
		} else {
			relPath = pkgRel
		}
	case strings.HasPrefix(raw, "//"):
		pkg, file, ok := strings.Cut(raw[2:], ":")
		if !ok {
			return "", "", fmt.Errorf("expected a label of a file in the form //path/to:file, got %q", raw)
		}
		file = path.Clean(file)
		if file == "." || file == ".." || path.IsAbs(file) || strings.HasPrefix(file, "../") {
			return "", "", fmt.Errorf("invalid source path %q", raw)
		}
		if repoRel {
			if pkg != "" {
				relPath = pkg + "/" + file
			} else {
				relPath = file
			}
		} else {
			if !hasPkgPath || pkg != pkgPath {
				return "", "", fmt.Errorf("source %q is outside package; use default basename flattening, preserve_repo_relative_paths = True, or host_test_data_map()", raw)
			}
			relPath = file
		}
	default:
		pkgRel := path.Clean(strings.TrimPrefix(raw, ":"))
		if pkgRel == "." || pkgRel == ".." || path.IsAbs(pkgRel) || strings.HasPrefix(pkgRel, "../") {
			return "", "", fmt.Errorf("source %q must be a path inside the package", raw)
		}
		if repoRel {
			if !hasPkgPath {
				return "", "", fmt.Errorf("%s %q with preserve_repo_relative_paths = True and generated sources requires package path context", rule, name)
			}
			if pkgPath != "" {
				relPath = pkgPath + "/" + pkgRel
			} else {
				relPath = pkgRel
			}
		} else {
			relPath = pkgRel
		}
	}
	return gnSrc, relPath, nil
}

type hostTestDataGroup struct {
	outputDir     string // relative to $root_out_dir ("" means $root_out_dir itself)
	literalDest   string // non-empty when emitting a literal output path instead of {{source_file_part}}
	singleDest    string // tracks exact destPath of the first entry (used for 1-entry map groups)
	sources       []string
	genDeps       []string
	seenGenDep    map[string]bool
	preferLiteral bool
}

func (g *hostTestDataGroup) addSource(gnSrc, destPath, genDep string) {
	if len(g.sources) == 0 {
		g.singleDest = destPath
	}
	g.sources = append(g.sources, gnSrc)
	if genDep != "" {
		if g.seenGenDep == nil {
			g.seenGenDep = map[string]bool{}
		}
		if !g.seenGenDep[genDep] {
			g.seenGenDep[genDep] = true
			g.genDeps = append(g.genDeps, genDep)
		}
	}
}

func (g *hostTestDataGroup) gnOutputPattern() string {
	if g.literalDest != "" {
		return "$root_out_dir/" + g.literalDest
	}
	if g.preferLiteral && len(g.sources) == 1 && g.singleDest != "" {
		return "$root_out_dir/" + g.singleDest
	}
	if g.outputDir == "" {
		return "$root_out_dir/{{source_file_part}}"
	}
	return "$root_out_dir/" + g.outputDir + "/{{source_file_part}}"
}

func formatGNStringList(attrName string, values []string) []string {
	if len(values) == 1 {
		return []string{fmt.Sprintf("%s = [ %s ]", attrName, gnQuote(values[0]))}
	}
	lines := []string{attrName + " = ["}
	for _, v := range values {
		lines = append(lines, indentPrefix+gnQuote(v)+",")
	}
	lines = append(lines, "]")
	return lines
}

// mergeDepsLines converts optional user `deps` and auto-generated `$generated_deps`
// into GN `deps` assignment line(s), avoiding duplicate labels when user `deps`
// is a list literal.
func mergeDepsLines(rule string, depsArg, genDepsArg *syntax.BinaryExpr) ([]string, error) {
	if depsArg == nil && genDepsArg == nil {
		return nil, nil
	}
	if depsArg == nil {
		return attrAssignmentToGN(genDepsArg, rule, nil, false, false)
	}
	if genDepsArg == nil {
		return attrAssignmentToGN(depsArg, rule, nil, false, false)
	}

	// If user `deps` is a non-overwritten list literal, append any new
	// generated deps into a cloned list so GN gets a single `deps = [...]`.
	if _, hasRaw := overwrittenRaw(depsArg); !hasRaw {
		if userList, ok := unwrapParenExpr(depsArg.Y).(*syntax.ListExpr); ok {
			if genList, ok := unwrapParenExpr(genDepsArg.Y).(*syntax.ListExpr); ok {
				existing := map[string]bool{}
				for _, elem := range userList.List {
					if skip, err := hasSkipAnnotation(elem); err != nil {
						return nil, err
					} else if skip {
						continue
					}
					if s, err := stringLiteralValue(elem); err == nil {
						existing[s] = true
					}
				}
				merged := slices.Clone(userList.List)
				for _, elem := range genList.List {
					if s, err := stringLiteralValue(elem); err == nil && !existing[s] {
						merged = append(merged, elem)
						existing[s] = true
					}
				}
				cloned := *depsArg
				cloned.Y = &syntax.ListExpr{List: merged}
				return attrAssignmentToGN(&cloned, rule, nil, false, false)
			}
		}
	}

	var out []string
	if !attrUnconditionallyInitializesGNVarWithConfig(depsArg, rule, nil) {
		out = append(out, "deps = []")
	}
	lines, err := attrAssignmentToGN(depsArg, rule, nil, false, false)
	if err != nil {
		return nil, err
	}
	out = append(out, lines...)
	genLines, err := attrAssignmentToGN(genDepsArg, rule, nil, true, false)
	if err != nil {
		return nil, err
	}
	return append(out, genLines...), nil
}

// hostTestDataFilesToGN converts a Bazel `host_test_data_files()` call to GN
// `host_test_data()` target(s) wrapped in `if (is_host)`.
//
// Files are copied under `$root_out_dir` (matching the Fuchsia GN convention so
// host toolchain variants such as ASan or coverage do not collide on shared
// `$root_build_dir` outputs).
func hostTestDataFilesToGN(call *syntax.CallExpr, pkgPath string, hasPkgPath bool) ([]string, error) {
	var name, destDir, stripPrefix string
	var preservePkgRel, preserveRepoRel bool
	var srcsArg, depsArg, genDepsArg, testonlyArg, visArg, tagsArg *syntax.BinaryExpr
	var genDepByPath map[string]string
	var wrappingConditions []string
	var testonlyExplicitFalse bool

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return nil, fmt.Errorf("%s only accepts keyword arguments, got %T", hostTestDataFilesRule, arg)
		}
		shouldSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return nil, fmt.Errorf("failed to check skip annotation: %v", err)
		}
		if shouldSkip {
			continue
		}
		if hasRawAttributeAnnotation(binaryExpr) {
			return nil, fmt.Errorf("found raw_attribute annotation on attribute, it should be above the target definition to take effect")
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return nil, fmt.Errorf("expected identifier for argument name, got %T", binaryExpr.X)
		}

		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("%s name: %v", hostTestDataFilesRule, err)
			}
		case "srcs":
			srcsArg = binaryExpr
		case "dest_dir":
			raw, err := stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("%s dest_dir: %v", hostTestDataFilesRule, err)
			}
			destDir = raw
		case "preserve_package_relative_paths":
			preservePkgRel, err = parseBoolLiteral(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("%s preserve_package_relative_paths: %v", hostTestDataFilesRule, err)
			}
		case "strip_prefix":
			raw, err := stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("%s strip_prefix: %v", hostTestDataFilesRule, err)
			}
			stripPrefix = raw
		case "preserve_repo_relative_paths":
			preserveRepoRel, err = parseBoolLiteral(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("%s preserve_repo_relative_paths: %v", hostTestDataFilesRule, err)
			}
		case "deps":
			depsArg = binaryExpr
		case generatedDepsAttr:
			genDepsArg = binaryExpr
		case internalGenSourceDepsAttr:
			genDepByPath = parseGenSourceDeps(binaryExpr.Y)
		case "testonly":
			v, err := parseBoolLiteral(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("%s testonly: %v", hostTestDataFilesRule, err)
			}
			testonlyExplicitFalse = !v
			testonlyArg = binaryExpr
		case "visibility":
			visArg = binaryExpr
		case "tags":
			tagsArg = binaryExpr
		case "target_compatible_with":
			wrappingConditions, err = targetCompatibleWithToGNConditions(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("converting Bazel target_compatible_with to GN conditions: %v", err)
			}
		default:
			return nil, fmt.Errorf("bazel2gn doesn't support attribute %q of %s; use # @bazel2gn:skip and write the GN copy by hand", ident.Name, hostTestDataFilesRule)
		}
	}

	if name == "" {
		return nil, fmt.Errorf("missing `name` attribute in %s", hostTestDataFilesRule)
	}
	if srcsArg == nil {
		return nil, fmt.Errorf("missing `srcs` attribute in %s %q", hostTestDataFilesRule, name)
	}
	if preservePkgRel && stripPrefix != "" {
		return nil, fmt.Errorf("%s %q cannot set both `preserve_package_relative_paths = True` and `strip_prefix`", hostTestDataFilesRule, name)
	}
	if preservePkgRel && preserveRepoRel {
		return nil, fmt.Errorf("%s %q cannot set both `preserve_package_relative_paths = True` and `preserve_repo_relative_paths = True`", hostTestDataFilesRule, name)
	}
	if preserveRepoRel && stripPrefix != "" {
		return nil, fmt.Errorf("%s %q cannot set both `preserve_repo_relative_paths = True` and `strip_prefix`", hostTestDataFilesRule, name)
	}

	var err error
	destDir, err = normalizeHostTestDataRelDir(destDir, hostTestDataFilesRule, name, "dest_dir")
	if err != nil {
		return nil, err
	}
	stripPrefix, err = normalizeHostTestDataRelDir(stripPrefix, hostTestDataFilesRule, name, "strip_prefix")
	if err != nil {
		return nil, err
	}

	_, hasRawSrcs := overwrittenRaw(srcsArg)
	if !hasRawSrcs {
		if list, ok := unwrapParenExpr(srcsArg.Y).(*syntax.ListExpr); ok {
			nonSkipped := 0
			for _, elem := range list.List {
				if skip, err := hasSkipAnnotation(elem); err != nil {
					return nil, err
				} else if !skip {
					nonSkipped++
				}
			}
			if nonSkipped == 0 {
				return nil, fmt.Errorf("%s %q requires at least one file in `srcs`", hostTestDataFilesRule, name)
			}
		}
	}

	var tagsLines []string
	if tagsArg != nil {
		tagsLines, err = tagsToGN(tagsArg.Y, hostTestDataFilesRule, false)
		if err != nil {
			return nil, fmt.Errorf("converting %s tags: %v", hostTestDataFilesRule, err)
		}
	}

	wrappingConditions = ensureHostCondition(wrappingConditions)
	baseDir := "$root_out_dir"
	if destDir != "" {
		baseDir += "/" + destDir
	}

	var hasGen, hasOut bool
	if !hasRawSrcs {
		hasGen, hasOut, err = hasGeneratedPathInExpr(srcsArg.Y)
		if err != nil {
			return nil, err
		}
	}

	// Fast paths that emit a single GN `host_test_data(name)` using GN source
	// expansion placeholders directly (supporting `select()` and variables in
	// `srcs`).
	singlePlaceholder := ""
	switch {
	case !preservePkgRel && !preserveRepoRel && stripPrefix == "":
		singlePlaceholder = baseDir + "/{{source_file_part}}"
	case preserveRepoRel && !hasGen && !hasOut:
		singlePlaceholder = baseDir + "/{{source_root_relative_dir}}/{{source_file_part}}"
	case preservePkgRel && !hasGen && !hasOut:
		if !hasRawSrcs {
			if err := validatePackageLocalSrcsExpr(srcsArg.Y, hostTestDataFilesRule, name, pkgPath, hasPkgPath); err != nil {
				return nil, err
			}
		}
		singlePlaceholder = baseDir + "/{{source_target_relative}}"
	}

	if singlePlaceholder != "" {
		return emitSingleHostTestData(
			hostTestDataFilesRule, name, srcsArg, singlePlaceholder,
			depsArg, genDepsArg, testonlyArg, visArg, tagsLines, wrappingConditions,
		)
	}

	// Expanded path: either `strip_prefix` is set or generated files prevent
	// using `{{source_target_relative}}` / `{{source_root_relative_dir}}`.
	if hasRawSrcs {
		return nil, fmt.Errorf("%s %q does not support raw_overwrite on srcs with strip_prefix; use # @bazel2gn:skip and write the GN copy by hand", hostTestDataFilesRule, name)
	}
	srcsList, ok := unwrapParenExpr(srcsArg.Y).(*syntax.ListExpr)
	if !ok {
		return nil, fmt.Errorf("%s %q srcs must be a list literal when using strip_prefix or generated sources, got %T", hostTestDataFilesRule, name, srcsArg.Y)
	}

	var groups []*hostTestDataGroup
	groupByDir := map[string]*hostTestDataGroup{}
	seenDest := map[string]string{}

	for _, elem := range srcsList.List {
		if skip, err := hasSkipAnnotation(elem); err != nil {
			return nil, err
		} else if skip {
			continue
		}
		lit, ok := unwrapParenExpr(elem).(*syntax.Literal)
		if !ok {
			return nil, fmt.Errorf("%s %q srcs must contain string literals when using strip_prefix or generated sources, got %T", hostTestDataFilesRule, name, elem)
		}
		gnSrc, relPath, err := resolveHostTestDataSrc(lit, hostTestDataFilesRule, name, pkgPath, hasPkgPath, preserveRepoRel)
		if err != nil {
			return nil, err
		}
		destRel := relPath
		if stripPrefix != "" {
			prefix := stripPrefix + "/"
			if !strings.HasPrefix(relPath, prefix) {
				return nil, fmt.Errorf("%s %q source %q (package-relative %q) does not start with strip_prefix %q", hostTestDataFilesRule, name, lit.Value, relPath, stripPrefix)
			}
			destRel = strings.TrimPrefix(relPath, prefix)
		}
		destPath := destRel
		if destDir != "" {
			destPath = destDir + "/" + destRel
		}
		if prev, dup := seenDest[destPath]; dup {
			if prev != gnSrc {
				return nil, fmt.Errorf("%s %q maps multiple sources to %q: %q and %q", hostTestDataFilesRule, name, destPath, prev, gnSrc)
			}
			continue
		}
		seenDest[destPath] = gnSrc

		dir := path.Dir(destPath)
		if dir == "." {
			dir = ""
		}
		g, ok := groupByDir[dir]
		if !ok {
			g = &hostTestDataGroup{outputDir: dir}
			groupByDir[dir] = g
			groups = append(groups, g)
		}
		g.addSource(gnSrc, destPath, genDepByPath[gnSrc])
	}

	if len(groups) == 0 {
		return nil, fmt.Errorf("%s %q requires at least one file in `srcs`", hostTestDataFilesRule, name)
	}

	return emitGroupedHostTestData(
		hostTestDataFilesRule, name, groups,
		depsArg, genDepsArg, testonlyArg, testonlyExplicitFalse, visArg, tagsLines, wrappingConditions,
	)
}

// hostTestDataMapToGN converts a Bazel `host_test_data_map()` call to GN
// `host_test_data()` target(s) wrapped in `if (is_host)`.
func hostTestDataMapToGN(call *syntax.CallExpr) ([]string, error) {
	var name string
	var filesMapArg, genDepsArg, testonlyArg, visArg, tagsArg *syntax.BinaryExpr
	var genDepByPath map[string]string
	var wrappingConditions []string
	var testonlyExplicitFalse bool

	for _, arg := range call.Args {
		binaryExpr, ok := arg.(*syntax.BinaryExpr)
		if !ok || binaryExpr.Op != syntax.EQ {
			return nil, fmt.Errorf("%s only accepts keyword arguments, got %T", hostTestDataMapRule, arg)
		}
		shouldSkip, err := hasSkipAnnotation(binaryExpr)
		if err != nil {
			return nil, fmt.Errorf("failed to check skip annotation: %v", err)
		}
		if shouldSkip {
			continue
		}
		if hasRawAttributeAnnotation(binaryExpr) {
			return nil, fmt.Errorf("found raw_attribute annotation on attribute, it should be above the target definition to take effect")
		}
		ident, ok := binaryExpr.X.(*syntax.Ident)
		if !ok {
			return nil, fmt.Errorf("expected identifier for argument name, got %T", binaryExpr.X)
		}

		switch ident.Name {
		case "name":
			name, err = stringLiteralValue(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("%s name: %v", hostTestDataMapRule, err)
			}
		case "files_map":
			filesMapArg = binaryExpr
		case generatedDepsAttr:
			genDepsArg = binaryExpr
		case internalGenSourceDepsAttr:
			genDepByPath = parseGenSourceDeps(binaryExpr.Y)
		case "testonly":
			v, err := parseBoolLiteral(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("%s testonly: %v", hostTestDataMapRule, err)
			}
			testonlyExplicitFalse = !v
			testonlyArg = binaryExpr
		case "visibility":
			visArg = binaryExpr
		case "tags":
			tagsArg = binaryExpr
		case "target_compatible_with":
			wrappingConditions, err = targetCompatibleWithToGNConditions(binaryExpr.Y)
			if err != nil {
				return nil, fmt.Errorf("converting Bazel target_compatible_with to GN conditions: %v", err)
			}
		default:
			return nil, fmt.Errorf("bazel2gn doesn't support attribute %q of %s; use # @bazel2gn:skip and write the GN copy by hand", ident.Name, hostTestDataMapRule)
		}
	}

	if name == "" {
		return nil, fmt.Errorf("missing `name` attribute in %s", hostTestDataMapRule)
	}
	if filesMapArg == nil {
		return nil, fmt.Errorf("missing `files_map` attribute in %s %q", hostTestDataMapRule, name)
	}
	if _, hasRaw := overwrittenRaw(filesMapArg); hasRaw {
		return nil, fmt.Errorf("%s %q does not support raw_overwrite on files_map; use # @bazel2gn:skip and write the GN copy by hand", hostTestDataMapRule, name)
	}
	dict, ok := unwrapParenExpr(filesMapArg.Y).(*syntax.DictExpr)
	if !ok {
		return nil, fmt.Errorf("%s %q files_map must be a dictionary literal, got %T; use # @bazel2gn:skip and write the GN copy by hand", hostTestDataMapRule, name, filesMapArg.Y)
	}

	var err error
	var tagsLines []string
	if tagsArg != nil {
		tagsLines, err = tagsToGN(tagsArg.Y, hostTestDataMapRule, false)
		if err != nil {
			return nil, fmt.Errorf("converting %s tags: %v", hostTestDataMapRule, err)
		}
	}

	var groups []*hostTestDataGroup
	groupByDir := map[string]*hostTestDataGroup{}
	seenDest := map[string]bool{}

	for _, entry := range dict.List {
		if skip, err := hasSkipAnnotation(entry); err != nil {
			return nil, err
		} else if skip {
			continue
		}
		kv, ok := entry.(*syntax.DictEntry)
		if !ok {
			return nil, fmt.Errorf("%s %q files_map entry must be a key-value pair, got %T", hostTestDataMapRule, name, entry)
		}
		rawDest, err := stringLiteralValue(kv.Key)
		if err != nil {
			return nil, fmt.Errorf("%s %q files_map key: %v", hostTestDataMapRule, name, err)
		}
		destPath, err := normalizeHostTestDataDestFile(rawDest, hostTestDataMapRule, name)
		if err != nil {
			return nil, err
		}
		if seenDest[destPath] {
			return nil, fmt.Errorf("%s %q files_map has duplicate destination path %q", hostTestDataMapRule, name, destPath)
		}
		seenDest[destPath] = true

		var gnSrc string
		if valOverwrite, hasValOverwrite := overwrittenValue(kv); hasValOverwrite {
			gnSrc = valOverwrite
		} else {
			srcLit, ok := unwrapParenExpr(kv.Value).(*syntax.Literal)
			if !ok {
				return nil, fmt.Errorf("%s %q files_map value for %q must be a string literal, got %T", hostTestDataMapRule, name, destPath, kv.Value)
			}
			if pathOverwrite, hasPathOverwrite := overwrittenPathOnAny(kv, kv.Value, srcLit); hasPathOverwrite {
				gnSrc = pathOverwrite
			} else {
				rawSrc, ok := srcLit.Value.(string)
				if !ok {
					return nil, fmt.Errorf("%s %q files_map value for %q must be a string literal, got %s", hostTestDataMapRule, name, destPath, srcLit.Raw)
				}
				if strings.HasPrefix(rawSrc, "$") {
					gnSrc = rawSrc
				} else {
					gnSrc, err = bazelFileLabelToGNPath(rawSrc)
					if err != nil {
						return nil, fmt.Errorf("%s %q files_map value %q: %v", hostTestDataMapRule, name, rawSrc, err)
					}
				}
			}
		}

		genDep := genDepByPath[gnSrc]
		if path.Base(destPath) != path.Base(gnSrc) {
			g := &hostTestDataGroup{literalDest: destPath, preferLiteral: true}
			g.addSource(gnSrc, destPath, genDep)
			groups = append(groups, g)
			continue
		}

		dir := path.Dir(destPath)
		if dir == "." {
			dir = ""
		}
		g, ok := groupByDir[dir]
		if !ok {
			g = &hostTestDataGroup{outputDir: dir, preferLiteral: true}
			groupByDir[dir] = g
			groups = append(groups, g)
		}
		g.addSource(gnSrc, destPath, genDep)
	}

	if len(groups) == 0 {
		return nil, fmt.Errorf("%s %q requires at least one entry in `files_map`", hostTestDataMapRule, name)
	}

	wrappingConditions = ensureHostCondition(wrappingConditions)
	return emitGroupedHostTestData(
		hostTestDataMapRule, name, groups,
		nil /*depsArg*/, genDepsArg, testonlyArg, testonlyExplicitFalse, visArg, tagsLines, wrappingConditions,
	)
}

func emitSingleHostTestData(
	rule, name string,
	srcsArg *syntax.BinaryExpr,
	outputPattern string,
	depsArg, genDepsArg, testonlyArg, visArg *syntax.BinaryExpr,
	tagsLines, wrappingConditions []string,
) ([]string, error) {
	var body []string
	if testonlyArg != nil {
		lines, err := attrAssignmentToGN(testonlyArg, rule, nil, false, false)
		if err != nil {
			return nil, fmt.Errorf("converting %s testonly: %v", rule, err)
		}
		body = append(body, lines...)
	}
	srcLines, err := attrAssignmentToGN(srcsArg, rule, nil, false, false)
	if err != nil {
		return nil, fmt.Errorf("converting %s srcs: %v", rule, err)
	}
	body = append(body, srcLines...)
	body = append(body, fmt.Sprintf("outputs = [ %s ]", gnQuote(outputPattern)))
	if visArg != nil {
		lines, err := attrAssignmentToGN(visArg, rule, nil, false, false)
		if err != nil {
			return nil, fmt.Errorf("converting %s visibility: %v", rule, err)
		}
		body = append(body, lines...)
	}
	depLines, err := mergeDepsLines(rule, depsArg, genDepsArg)
	if err != nil {
		return nil, fmt.Errorf("converting %s deps: %v", rule, err)
	}
	body = append(body, depLines...)
	body = append(body, tagsLines...)

	ret := []string{fmt.Sprintf("host_test_data(%s) {", gnQuote(name))}
	ret = append(ret, indent(body, 1)...)
	ret = append(ret, "}")
	return wrapGNConditions(ret, wrappingConditions), nil
}

func emitGroupedHostTestData(
	rule, name string,
	groups []*hostTestDataGroup,
	depsArg, genDepsArg, testonlyArg *syntax.BinaryExpr,
	testonlyExplicitFalse bool,
	visArg *syntax.BinaryExpr,
	tagsLines, wrappingConditions []string,
) ([]string, error) {
	if len(groups) == 1 {
		g := groups[0]
		var body []string
		if testonlyArg != nil {
			lines, err := attrAssignmentToGN(testonlyArg, rule, nil, false, false)
			if err != nil {
				return nil, fmt.Errorf("converting %s testonly: %v", rule, err)
			}
			body = append(body, lines...)
		}
		body = append(body, formatGNStringList("sources", g.sources)...)
		body = append(body, fmt.Sprintf("outputs = [ %s ]", gnQuote(g.gnOutputPattern())))
		if visArg != nil {
			lines, err := attrAssignmentToGN(visArg, rule, nil, false, false)
			if err != nil {
				return nil, fmt.Errorf("converting %s visibility: %v", rule, err)
			}
			body = append(body, lines...)
		}
		depLines, err := mergeDepsLines(rule, depsArg, genDepsArg)
		if err != nil {
			return nil, fmt.Errorf("converting %s deps: %v", rule, err)
		}
		body = append(body, depLines...)
		body = append(body, tagsLines...)

		ret := []string{fmt.Sprintf("host_test_data(%s) {", gnQuote(name))}
		ret = append(ret, indent(body, 1)...)
		ret = append(ret, "}")
		return wrapGNConditions(ret, wrappingConditions), nil
	}

	var ret []string
	subTargets := make([]string, 0, len(groups))
	for i, g := range groups {
		subName := fmt.Sprintf("%s.%d", name, i)
		subTargets = append(subTargets, ":"+subName)

		var subBody []string
		if testonlyExplicitFalse {
			subBody = append(subBody, "testonly = false")
		}
		// Include `:<subName>` alongside `:<name>` so host variant toolchains
		// (e.g. host_x64-asan) satisfy GN visibility checks when
		// `//build/testing/host_test_data.gni` adds
		// `deps += [ ":$main_target_name(${toolchain_variant.base})" ]`.
		subBody = append(subBody, formatGNStringList("visibility", []string{":" + name, ":" + subName})...)
		subBody = append(subBody, formatGNStringList("sources", g.sources)...)
		subBody = append(subBody, fmt.Sprintf("outputs = [ %s ]", gnQuote(g.gnOutputPattern())))
		if len(g.genDeps) > 0 {
			subBody = append(subBody, formatGNStringList("deps", g.genDeps)...)
		}

		ret = append(ret, fmt.Sprintf("host_test_data(%s) {", gnQuote(subName)))
		ret = append(ret, indent(subBody, 1)...)
		ret = append(ret, "}")
	}

	var groupBody []string
	if testonlyExplicitFalse {
		groupBody = append(groupBody, "testonly = false")
	} else {
		groupBody = append(groupBody, "testonly = true")
	}
	if visArg != nil {
		lines, err := attrAssignmentToGN(visArg, rule, nil, false, false)
		if err != nil {
			return nil, fmt.Errorf("converting %s visibility: %v", rule, err)
		}
		groupBody = append(groupBody, lines...)
	}
	groupBody = append(groupBody, formatGNStringList("public_deps", subTargets)...)
	if depsArg != nil {
		lines, err := attrAssignmentToGN(depsArg, rule, nil, false, false)
		if err != nil {
			return nil, fmt.Errorf("converting %s deps: %v", rule, err)
		}
		groupBody = append(groupBody, lines...)
	}
	groupBody = append(groupBody, tagsLines...)

	ret = append(ret, fmt.Sprintf("group(%s) {", gnQuote(name)))
	ret = append(ret, indent(groupBody, 1)...)
	ret = append(ret, "}")
	return wrapGNConditions(ret, wrappingConditions), nil
}

func wrapGNConditions(lines, wrappingConditions []string) []string {
	if len(wrappingConditions) == 0 {
		return lines
	}
	ret := append([]string{
		fmt.Sprintf("if (%s) {", strings.Join(wrappingConditions, " && ")),
	}, indent(lines, 1)...)
	return append(ret, "}")
}
