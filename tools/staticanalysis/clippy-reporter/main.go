// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Package main implements a parser for clippy JSON files generated
// by the build system that determines which clippy findings to report based on
// a list of affected files. It integrates with shac (see //scripts/shac).
//
// Clippy runs within the build system because it needs access to each Rust
// library's full dependency tree, and it outputs files within the build
// directory containing Clippy findings, so this checker reads findings from
// those files (and assumes they've already been built) rather than running
// Clippy itself.
//
// TODO(olivernewman): Consider deleting this tool and having shac into the same
// Python code used by `fx clippy` instead.
package main

import (
	"bytes"
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"unicode/utf8"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/lib/jsonutil"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
	"go.fuchsia.dev/fuchsia/tools/staticanalysis"
)

type clippyReporter struct {
	buildDir      string
	checkoutDir   string
	clippyTargets []build.ClippyTarget
}

func (c *clippyReporter) report(ctx context.Context, path string) ([]*staticanalysis.Finding, error) {
	buildRelPath, err := filepath.Rel(c.buildDir, filepath.Join(c.checkoutDir, path))
	if err != nil {
		return nil, err
	}
	clippyTarget, hasClippy := c.clippyTargetForFile(buildRelPath)
	if !hasClippy {
		return nil, nil
	}

	// Make sure the Clippy output file was built.
	outputPath := filepath.Join(c.buildDir, clippyTarget.Output)
	outputStat, err := os.Stat(outputPath)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			// TODO(olivernewman): consider making these failures blocking once
			// we're confident that the configuration is correct and the files
			// always exist when they should.
			logger.Warningf(ctx, "clippy output file %s for source file %s does not exist", clippyTarget.Output, path)
			return nil, nil
		}
		return nil, err
	}

	// Skip stale Clippy outputs when the source file has been modified since
	// the artifact was built (for example after `shac fix` applies a fix,
	// `rustfmt` reformats the file, or a developer edits it without rebuilding).
	sourcePath := filepath.Join(c.checkoutDir, path)
	if sourceStat, err := os.Stat(sourcePath); err == nil {
		if sourceStat.ModTime().After(outputStat.ModTime()) {
			logger.Warningf(ctx, "clippy output file %s is older than source file %s; skipping stale findings", clippyTarget.Output, path)
			return nil, nil
		}
	} else if !errors.Is(err, os.ErrNotExist) {
		return nil, err
	}

	contents, err := os.ReadFile(outputPath)
	if err != nil {
		return nil, err
	}
	contents = bytes.TrimSpace(contents)
	// Consider an empty file to have no Clippy findings.
	if len(contents) == 0 {
		return nil, nil
	}

	var findings []*staticanalysis.Finding
	var sourceLines [][]byte
	sourceLinesLoaded := false

	// The clippy file is in JSON lines format.
	for _, line := range bytes.Split(contents, []byte("\n")) {
		var result clippyResult
		if err := json.Unmarshal(line, &result); err != nil {
			return nil, fmt.Errorf("failed to unmarshal clippy output line (%q): %w", line, err)
		}

		primarySpan, ok := result.primarySpan()
		if !ok {
			// Skip any result that doesn't have any primary span. This will be
			// the case for e.g. results that have no spans because they just
			// summarize other results from the same library.
			continue
		}

		spanPath, err := c.buildPathToCheckoutPath(primarySpan.FileName)
		if err != nil {
			return nil, err
		}
		// Each Clippy output file contains the findings from an entire Rust
		// library that may contain many files, so skip findings from any
		// file besides the one we're currently checking.
		if spanPath != path {
			continue
		}

		if !sourceLinesLoaded {
			sourceLinesLoaded = true
			sourceContents, err := os.ReadFile(sourcePath)
			if err != nil && !errors.Is(err, os.ErrNotExist) {
				return nil, err
			}
			if err == nil {
				sourceLines = bytes.Split(sourceContents, []byte("\n"))
			}
		}

		primaryCol := charColToByteCol(sourceLines, primarySpan.LineStart, primarySpan.ColumnStart)
		primaryEndCol := charColToByteCol(sourceLines, primarySpan.LineEnd, primarySpan.ColumnEnd)

		var suggestions [][]staticanalysis.Edit
		hasRejectedSuggestion := false

		messageLines := []string{result.Message}

		// Clippy output often contains "help" messages providing suggestions
		// for fixes and links to documentation. Append these messages to the
		// finding's text.
		for _, child := range result.Children {
			if child.Level != "help" {
				continue
			}

			sugEdits, status, err := c.parseHelpSuggestion(child, path, sourceLines)
			if err != nil {
				return nil, err
			}
			switch status {
			case suggestionValid:
				suggestions = append(suggestions, sugEdits)
			case suggestionRejected:
				hasRejectedSuggestion = true
			}

			if child.Message == "" {
				continue
			}
			if repl, ok := singleLineReplacement(child); ok {
				messageLines = append(messageLines, fmt.Sprintf(
					"help: %s: `%s`", child.Message, repl,
				))
			} else {
				messageLines = append(messageLines, fmt.Sprintf("help: %s", child.Message))
			}
		}

		var replacements []string
		var edits []staticanalysis.Edit
		// Skip emitting edits and replacements if any help child offered a
		// rejected suggestion, so a surviving alternative is never auto-applied
		// as if it were the only unambiguous fix.
		if !hasRejectedSuggestion {
			if len(suggestions) == 1 {
				edits = suggestions[0]
			} else if len(suggestions) > 1 {
				// shac's `edits` represents a single atomic fix, while
				// `replacements` supports multiple alternative suggestions on
				// the finding's primary span. Only emit `replacements` when
				// every suggestion is a single edit matching `primarySpan`.
				allMatchPrimary := true
				for _, sugEdits := range suggestions {
					if len(sugEdits) != 1 ||
						sugEdits[0].Line != primarySpan.LineStart ||
						sugEdits[0].EndLine != primarySpan.LineEnd ||
						sugEdits[0].Col != primaryCol ||
						sugEdits[0].EndCol != primaryEndCol {
						allMatchPrimary = false
						break
					}
				}
				if allMatchPrimary {
					for _, sugEdits := range suggestions {
						replacements = append(replacements, sugEdits[0].Replacement)
					}
				}
			}
		}

		messageLines = append(messageLines, fmt.Sprintf("To reproduce locally, run `fx clippy -f %s`", path))

		lintID := strings.TrimPrefix(result.Code.Code, "clippy::")
		category := fmt.Sprintf("Clippy/%s/%s", result.Level, lintID)

		findings = append(findings, &staticanalysis.Finding{
			Category:     category,
			Message:      strings.Join(messageLines, "\n\n"),
			Path:         path,
			Line:         primarySpan.LineStart,
			EndLine:      primarySpan.LineEnd,
			Col:          primaryCol,
			EndCol:       primaryEndCol,
			Replacements: replacements,
			Edits:        edits,
		})
	}

	return findings, nil
}

type suggestionStatus int

const (
	// suggestionNone indicates a help child with no suggested replacement spans.
	suggestionNone suggestionStatus = iota
	// suggestionValid indicates a help child whose replacement spans form a
	// valid, non-overlapping, MachineApplicable same-file edit set.
	suggestionValid
	// suggestionRejected indicates a help child that offered a suggested
	// replacement that cannot be safely emitted as an automated fix.
	suggestionRejected
)

// parseHelpSuggestion extracts a validated, non-overlapping set of same-file
// edits from a single "help" child diagnostic.
func (c *clippyReporter) parseHelpSuggestion(
	child clippyResult,
	path string,
	sourceLines [][]byte,
) ([]staticanalysis.Edit, suggestionStatus, error) {
	hasReplacementSpan := false
	var edits []staticanalysis.Edit
	for _, span := range child.Spans {
		// Some suggestions have multiple primary spans to indicate that
		// multiple separate chunks of text need to be updated - e.g. adding
		// opening and closing parentheses around a multiline block of code.
		if !span.Primary || span.SuggestedReplacement == nil {
			continue
		}
		hasReplacementSpan = true
		// Match `cargo clippy --fix` and `ruff_lint` by only emitting
		// MachineApplicable fixes, since `shac fix` / `fx lint --fix` applies
		// edits on warnings automatically.
		if span.SuggestionApplicability != "MachineApplicable" {
			return nil, suggestionRejected, nil
		}
		spanPath, err := c.buildPathToCheckoutPath(span.FileName)
		if err != nil {
			return nil, suggestionNone, err
		}
		if spanPath != path {
			// shac.edit() only supports edits within the finding's own file.
			// Reject the entire suggestion rather than emitting a partial fix.
			return nil, suggestionRejected, nil
		}
		if !isValidEditSpan(span) {
			return nil, suggestionRejected, nil
		}
		if span.LineStart == span.LineEnd && span.ColumnStart == span.ColumnEnd && *span.SuggestedReplacement == "" {
			// Skip zero-width no-op edits.
			continue
		}
		edits = append(edits, staticanalysis.Edit{
			Line:        span.LineStart,
			EndLine:     span.LineEnd,
			Col:         charColToByteCol(sourceLines, span.LineStart, span.ColumnStart),
			EndCol:      charColToByteCol(sourceLines, span.LineEnd, span.ColumnEnd),
			Replacement: *span.SuggestedReplacement,
		})
	}
	if !hasReplacementSpan {
		return nil, suggestionNone, nil
	}
	if len(edits) == 0 {
		return nil, suggestionRejected, nil
	}
	slices.SortFunc(edits, func(a, b staticanalysis.Edit) int {
		return cmp.Or(
			cmp.Compare(a.Line, b.Line),
			cmp.Compare(a.Col, b.Col),
			cmp.Compare(a.EndLine, b.EndLine),
			cmp.Compare(a.EndCol, b.EndCol),
		)
	})
	if hasOverlappingEdits(edits) {
		return nil, suggestionRejected, nil
	}
	return edits, suggestionValid, nil
}

// singleLineReplacement returns the replacement text when `child` has a single
// primary replacement span whose replacement is non-empty and fits on one line.
// This is extracted independently of applicability so non-MachineApplicable
// single-span help messages still include their inline snippet even when edits
// and replacements are suppressed.
func singleLineReplacement(child clippyResult) (string, bool) {
	var repl string
	count := 0
	for _, span := range child.Spans {
		if !span.Primary || span.SuggestedReplacement == nil {
			continue
		}
		count++
		if count > 1 {
			return "", false
		}
		repl = *span.SuggestedReplacement
	}
	if count != 1 || repl == "" || strings.Contains(repl, "\n") {
		return "", false
	}
	return repl, true
}

// charColToByteCol converts a 1-based Unicode scalar-value column (as emitted
// by rustc/clippy) on 1-based `line` into a 1-based UTF-8 byte column (as
// expected by shac). Returns `col` unchanged if `sourceLines` is nil, `line`
// is out of range, or `col < 1`.
func charColToByteCol(sourceLines [][]byte, line, col int) int {
	if line < 1 || line > len(sourceLines) || col < 1 {
		return col
	}
	b := sourceLines[line-1]
	byteOffset := 0
	remaining := col - 1
	for remaining > 0 && byteOffset < len(b) {
		_, size := utf8.DecodeRune(b[byteOffset:])
		byteOffset += size
		remaining--
	}
	return byteOffset + remaining + 1
}

func isValidEditSpan(s clippySpan) bool {
	if s.LineStart < 1 || s.LineEnd < s.LineStart {
		return false
	}
	if s.ColumnStart < 1 || s.ColumnEnd < 1 {
		return false
	}
	if s.LineStart == s.LineEnd && s.ColumnEnd < s.ColumnStart {
		return false
	}
	return true
}

func compareEditPos(lineA, colA, lineB, colB int) int {
	return cmp.Or(cmp.Compare(lineA, lineB), cmp.Compare(colA, colB))
}

func hasOverlappingEdits(sortedEdits []staticanalysis.Edit) bool {
	for i := range len(sortedEdits) - 1 {
		a, b := sortedEdits[i], sortedEdits[i+1]
		if compareEditPos(a.EndLine, a.EndCol, b.Line, b.Col) > 0 {
			return true
		}
		aZero := a.Line == a.EndLine && a.Col == a.EndCol
		bZero := b.Line == b.EndLine && b.Col == b.EndCol
		if aZero && bZero && a.Line == b.Line && a.Col == b.Col {
			return true
		}
	}
	return false
}

// clippyTargetForFile returns the Clippy output target for the library that a
// given source file is included in. If the file is not associated with any
// Clippy target, returns false.
func (c *clippyReporter) clippyTargetForFile(buildRelPath string) (target build.ClippyTarget, ok bool) {
	for _, target := range c.clippyTargets {
		if target.DisableClippy {
			continue
		}
		if slices.Contains(target.Sources, buildRelPath) {
			return target, true
		}
	}
	return build.ClippyTarget{}, false
}

// buildPathToCheckoutPath converts a path relative to the build directory into
// a source-relative path with platform-agnostic separators.
//
// E.g. "../../src/foo/bar.py" -> "src/foo/bar.py".
func (c *clippyReporter) buildPathToCheckoutPath(path string) (string, error) {
	absPath := filepath.Clean(filepath.Join(c.buildDir, path))
	path, err := filepath.Rel(c.checkoutDir, absPath)
	if err != nil {
		return "", err
	}
	return filepath.ToSlash(path), nil
}

// clippyResult represents one clippy finding.
type clippyResult struct {
	// Message is the human-readable explanation of the finding.
	Message string     `json:"message"`
	Code    clippyCode `json:"code"`
	// Level is the severity of the finding, e.g. "warning".
	Level string `json:"level"`
	// Spans is the file ranges that the finding applies to.
	Spans []clippySpan `json:"spans"`
	// Children lists auxiliary information that may be helpful for
	// understanding the lint result (help messages, references to related code,
	// etc.).
	Children []clippyResult `json:"children"`
}

// primarySpan returns the first (presumed only) primary span, if any, of this
// clippy result. It returns false if no primary span was found.
func (cr *clippyResult) primarySpan() (clippySpan, bool) {
	var primarySpans []clippySpan
	for _, s := range cr.Spans {
		if s.Primary {
			primarySpans = append(primarySpans, s)
		}
	}
	if len(primarySpans) == 0 {
		return clippySpan{}, false
	}
	// Some Clippy lints such as `uninit_vec` have multiple primary spans.
	// We'll always use the first one.
	return primarySpans[0], true
}

type clippyCode struct {
	// Code is the codename for this result type plus a "clippy::" prefix, e.g.
	// "clippy::too_many_arguments".
	Code string `json:"code"`
}

type clippySpan struct {
	// Path relative to the build dir.
	FileName string `json:"file_name"`

	// Whether this is the primary span for the associated Clippy result.
	Primary bool `json:"is_primary"`

	// Suggested replacement text to fix the lint (optional).
	// A non-nil pointer to an empty string indicates a deletion.
	SuggestedReplacement *string `json:"suggested_replacement"`

	// SuggestionApplicability describes whether the suggestion can be applied
	// automatically (e.g. "MachineApplicable", "MaybeIncorrect",
	// "HasPlaceholders", "Unspecified").
	SuggestionApplicability string `json:"suggestion_applicability"`

	LineStart int `json:"line_start"`
	LineEnd   int `json:"line_end"`

	ColumnStart int `json:"column_start"`
	ColumnEnd   int `json:"column_end"`
}

func mainImpl() error {
	var filesJSON string
	var checkoutDir string
	var buildDir string
	flag.StringVar(&filesJSON, "files-json", "", "JSON manifest of files to analyze")
	flag.StringVar(&checkoutDir, "checkout-dir", "", "Path to the Fuchsia checkout root")
	flag.StringVar(&buildDir, "build-dir", "", "Path to the Fuchsia build directory")
	flag.Parse()

	mod, err := build.NewModules(buildDir)
	if err != nil {
		return err
	}

	var paths []string
	if err := jsonutil.ReadFromFile(filesJSON, &paths); err != nil {
		return fmt.Errorf("failed to read -files-json: %w", err)
	}
	cr := clippyReporter{
		checkoutDir:   checkoutDir,
		buildDir:      buildDir,
		clippyTargets: mod.ClippyTargets(),
	}

	findings := []*staticanalysis.Finding{}
	for _, path := range paths {
		f, err := cr.report(context.Background(), path)
		if err != nil {
			return err
		}
		findings = append(findings, f...)
	}

	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	return enc.Encode(findings)
}

func main() {
	if err := mainImpl(); err != nil {
		log.Fatal(err)
	}
}
