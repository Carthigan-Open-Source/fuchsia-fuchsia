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

func hasRawAttr(rawAttrs []string, name string) bool {
	for _, raw := range rawAttrs {
		trimmed := strings.TrimSpace(raw)
		if rest, ok := strings.CutPrefix(trimmed, name); ok {
			if rest == "" || rest[0] == ' ' || rest[0] == '\t' || rest[0] == '=' || rest[0] == '+' || rest[0] == '-' {
				return true
			}
		}
	}
	return false
}

func validateHwregAsmHeaderOutputName(outputName string) error {
	if outputName == "" {
		return errors.New("`output_name` must not be empty")
	}
	if strings.HasPrefix(outputName, "/") || strings.HasSuffix(outputName, "/") {
		return fmt.Errorf("`output_name` must be a relative file path without leading or trailing '/': got %q", outputName)
	}
	if strings.Contains(outputName, "\\") {
		return fmt.Errorf("`output_name` must use '/' separators: got %q", outputName)
	}
	segments := strings.Split(outputName, "/")
	if slices.Contains(segments, "") || slices.Contains(segments, ".") || slices.Contains(segments, "..") {
		return fmt.Errorf("`output_name` must be a normalized relative path: got %q", outputName)
	}
	return nil
}

// validateHwregAsmHeader verifies required attributes (`name`, `output_name`,
// and `srcs`) and validates `output_name` for `hwreg_asm_header()` targets.
func validateHwregAsmHeader(expr *syntax.CallExpr, rawAttrs []string) error {
	var name, outputName string
	var hasOutputName, hasSrcs bool
	for _, arg := range expr.Args {
		kv, ok := arg.(*syntax.BinaryExpr)
		if !ok || kv.Op != syntax.EQ {
			continue
		}
		if skip, err := hasSkipAnnotation(kv); err != nil {
			return fmt.Errorf("failed to check skip annotation: %v", err)
		} else if skip {
			continue
		}
		lhs, ok := kv.X.(*syntax.Ident)
		if !ok {
			continue
		}
		switch lhs.Name {
		case "name":
			val, err := stringLiteralValue(kv.Y)
			if err != nil {
				return fmt.Errorf("hwreg_asm_header `name` must be a string literal: %v", err)
			}
			name = val
		case "output_name":
			hasOutputName = true
			val, err := stringLiteralValue(kv.Y)
			if err != nil {
				return fmt.Errorf("hwreg_asm_header `output_name` must be a string literal: %v", err)
			}
			outputName = val
		case "srcs":
			hasSrcs = true
		}
	}
	if name == "" {
		return errors.New("missing `name` attribute in hwreg_asm_header")
	}
	if !hasSrcs && !hasRawAttr(rawAttrs, "sources") {
		return fmt.Errorf("missing `srcs` attribute in hwreg_asm_header %q", name)
	}
	if hasOutputName {
		if hasRawOutputNameAttr(rawAttrs) {
			return fmt.Errorf("hwreg_asm_header %q sets both output_name and a `# @bazel2gn:raw_attribute:output_name` annotation; remove the annotation", name)
		}
		if err := validateHwregAsmHeaderOutputName(outputName); err != nil {
			return fmt.Errorf("hwreg_asm_header %q: %w", name, err)
		}
	} else if !hasRawOutputNameAttr(rawAttrs) {
		return fmt.Errorf("missing `output_name` attribute in hwreg_asm_header %q", name)
	}
	return nil
}
