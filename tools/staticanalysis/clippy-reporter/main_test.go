// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/google/go-cmp/cmp"
	"github.com/google/go-cmp/cmp/cmpopts"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/staticanalysis"
)

func TestClippyReporter(t *testing.T) {
	defaultTargets := []build.ClippyTarget{
		{
			Output:  "foo.clippy",
			Sources: []string{"../../src/foo.rs"},
		},
	}

	tests := []struct {
		name          string
		path          string
		sourceFiles   map[string]string
		clippyTargets []build.ClippyTarget
		clippyOutputs map[string][]clippyResult
		expected      []*staticanalysis.Finding
	}{
		{
			name: "file with no clippy target",
			path: "src/bar.rs",
			clippyTargets: []build.ClippyTarget{
				{
					Output:  "bar.clippy",
					Sources: []string{"../../src/foo.rs"},
				},
			},
			expected: nil,
		},
		{
			name:          "single-span suggestion matching primary span",
			path:          "src/foo.rs",
			clippyTargets: defaultTargets,
			clippyOutputs: map[string][]clippyResult{
				"foo.clippy": {
					// Results without any primary span should be ignored.
					{
						Message: "1 lint failed",
						Code:    clippyCode{Code: "clippy::summary"},
						Level:   "warning",
					},
					// Findings from another file in the same crate should be ignored.
					{
						Message: "other file lint",
						Code:    clippyCode{Code: "clippy::other"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName:    "../../src/other.rs",
								Primary:     true,
								LineStart:   1,
								LineEnd:     1,
								ColumnStart: 1,
								ColumnEnd:   5,
							},
						},
					},
					{
						Message: "casting integer literal to `u64` is unnecessary",
						Code:    clippyCode{Code: "clippy::unnecessary_cast"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName: "../../src/foo.rs",
								// Non-primary spans should be ignored.
								Primary:     false,
								LineStart:   1,
								LineEnd:     1,
								ColumnStart: 4,
								ColumnEnd:   5,
							},
							{
								FileName:    "../../src/foo.rs",
								Primary:     true,
								LineStart:   100,
								LineEnd:     100,
								ColumnStart: 14,
								ColumnEnd:   24,
							},
						},
						Children: []clippyResult{
							{
								Message: "I am a note",
								// Children with level != "help" should be ignored.
								Level: "note",
							},
							{
								Message: "try",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("123_u64"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               100,
										LineEnd:                 100,
										ColumnStart:             14,
										ColumnEnd:               24,
									},
								},
							},
							{
								// A non-suggestion contextual help child (nil
								// SuggestedReplacement) must not suppress edits
								// from other help children.
								Message: "contextual help note",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:              true,
										SuggestedReplacement: nil,
										FileName:             "../../src/foo.rs",
										LineStart:            99,
										LineEnd:              99,
										ColumnStart:          1,
										ColumnEnd:            5,
									},
								},
							},
							{
								Message: "see https://clippy.example.com for docs",
								Level:   "help",
							},
						},
					},
				},
			},
			expected: []*staticanalysis.Finding{
				{
					Message: strings.Join([]string{
						"casting integer literal to `u64` is unnecessary",
						"help: try: `123_u64`",
						"help: contextual help note",
						"help: see https://clippy.example.com for docs",
						"To reproduce locally, run `fx clippy -f src/foo.rs`",
					}, "\n\n"),
					Category: "Clippy/warning/unnecessary_cast",
					Path:     "src/foo.rs",
					Line:     100,
					EndLine:  100,
					Col:      14,
					EndCol:   24,
					Edits: []staticanalysis.Edit{
						{
							Line:        100,
							EndLine:     100,
							Col:         14,
							EndCol:      24,
							Replacement: "123_u64",
						},
					},
				},
			},
		},
		{
			name:          "single-span deletion outside primary span with contextual nil span",
			path:          "src/foo.rs",
			clippyTargets: defaultTargets,
			clippyOutputs: map[string][]clippyResult{
				"foo.clippy": {
					{
						Message: "variable does not need to be mutable",
						Code:    clippyCode{Code: "unused_mut"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName:    "../../src/foo.rs",
								Primary:     true,
								LineStart:   7,
								LineEnd:     7,
								ColumnStart: 34,
								ColumnEnd:   35,
							},
						},
						Children: []clippyResult{
							{
								Message: "remove this `mut`",
								Level:   "help",
								Spans: []clippySpan{
									{
										// Contextual span without suggested_replacement (null in JSON)
										// must be ignored rather than treated as a deletion.
										Primary:              true,
										SuggestedReplacement: nil,
										FileName:             "../../src/foo.rs",
										LineStart:            7,
										LineEnd:              7,
										ColumnStart:          34,
										ColumnEnd:            35,
									},
									{
										Primary:                 true,
										SuggestedReplacement:    new(""),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               7,
										LineEnd:                 7,
										ColumnStart:             30,
										ColumnEnd:               34,
									},
								},
							},
						},
					},
				},
			},
			expected: []*staticanalysis.Finding{
				{
					Message: strings.Join([]string{
						"variable does not need to be mutable",
						"help: remove this `mut`",
						"To reproduce locally, run `fx clippy -f src/foo.rs`",
					}, "\n\n"),
					Category: "Clippy/warning/unused_mut",
					Path:     "src/foo.rs",
					Line:     7,
					EndLine:  7,
					Col:      34,
					EndCol:   35,
					Edits: []staticanalysis.Edit{
						{
							Line:        7,
							EndLine:     7,
							Col:         30,
							EndCol:      34,
							Replacement: "",
						},
					},
				},
			},
		},
		{
			name:          "multi-span suggestions sorted with deletions, adjacent spans, and insertions",
			path:          "src/foo.rs",
			clippyTargets: defaultTargets,
			clippyOutputs: map[string][]clippyResult{
				"foo.clippy": {
					{
						Message: "this `if` statement can be collapsed",
						Code:    clippyCode{Code: "clippy::collapsible_if"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName:    "../../src/foo.rs",
								Primary:     true,
								LineStart:   4,
								LineEnd:     8,
								ColumnStart: 5,
								ColumnEnd:   6,
							},
						},
						Children: []clippyResult{
							{
								Message: "collapse nested if block",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new(""),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               4,
										LineEnd:                 4,
										ColumnStart:             9,
										ColumnEnd:               11,
									},
									// Deliberately out of line order (matching clippy output).
									{
										Primary:                 true,
										SuggestedReplacement:    new(""),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               7,
										LineEnd:                 8,
										ColumnStart:             10,
										ColumnEnd:               6,
									},
									{
										Primary:                 true,
										SuggestedReplacement:    new("&&"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               5,
										LineEnd:                 5,
										ColumnStart:             9,
										ColumnEnd:               11,
									},
								},
							},
						},
					},
					{
						Message: "unneeded `return` statement",
						Code:    clippyCode{Code: "clippy::needless_return"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName:    "../../src/foo.rs",
								Primary:     true,
								LineStart:   12,
								LineEnd:     12,
								ColumnStart: 5,
								ColumnEnd:   13,
							},
						},
						Children: []clippyResult{
							{
								Message: "remove `return`",
								Level:   "help",
								// Adjacent disjoint spans on the same line: [12:5, 12:13) and [12:13, 12:14).
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("0"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               12,
										LineEnd:                 12,
										ColumnStart:             5,
										ColumnEnd:               13,
									},
									{
										Primary:                 true,
										SuggestedReplacement:    new(""),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               12,
										LineEnd:                 12,
										ColumnStart:             13,
										ColumnEnd:               14,
									},
								},
							},
						},
					},
					{
						Message: "variables can be used directly in the `format!` string",
						Code:    clippyCode{Code: "clippy::uninlined_format_args"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName:    "../../src/foo.rs",
								Primary:     true,
								LineStart:   15,
								LineEnd:     15,
								ColumnStart: 13,
								ColumnEnd:   29,
							},
						},
						Children: []clippyResult{
							{
								Message: "change this to",
								Level:   "help",
								// Zero-width insertion + deletion on the same line.
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("s"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               15,
										LineEnd:                 15,
										ColumnStart:             23,
										ColumnEnd:               23,
									},
									{
										Primary:                 true,
										SuggestedReplacement:    new(""),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               15,
										LineEnd:                 15,
										ColumnStart:             25,
										ColumnEnd:               28,
									},
								},
							},
						},
					},
				},
			},
			expected: []*staticanalysis.Finding{
				{
					Message: strings.Join([]string{
						"this `if` statement can be collapsed",
						"help: collapse nested if block",
						"To reproduce locally, run `fx clippy -f src/foo.rs`",
					}, "\n\n"),
					Category: "Clippy/warning/collapsible_if",
					Path:     "src/foo.rs",
					Line:     4,
					EndLine:  8,
					Col:      5,
					EndCol:   6,
					Edits: []staticanalysis.Edit{
						{Line: 4, EndLine: 4, Col: 9, EndCol: 11, Replacement: ""},
						{Line: 5, EndLine: 5, Col: 9, EndCol: 11, Replacement: "&&"},
						{Line: 7, EndLine: 8, Col: 10, EndCol: 6, Replacement: ""},
					},
				},
				{
					Message: strings.Join([]string{
						"unneeded `return` statement",
						"help: remove `return`",
						"To reproduce locally, run `fx clippy -f src/foo.rs`",
					}, "\n\n"),
					Category: "Clippy/warning/needless_return",
					Path:     "src/foo.rs",
					Line:     12,
					EndLine:  12,
					Col:      5,
					EndCol:   13,
					Edits: []staticanalysis.Edit{
						{Line: 12, EndLine: 12, Col: 5, EndCol: 13, Replacement: "0"},
						{Line: 12, EndLine: 12, Col: 13, EndCol: 14, Replacement: ""},
					},
				},
				{
					Message: strings.Join([]string{
						"variables can be used directly in the `format!` string",
						"help: change this to",
						"To reproduce locally, run `fx clippy -f src/foo.rs`",
					}, "\n\n"),
					Category: "Clippy/warning/uninlined_format_args",
					Path:     "src/foo.rs",
					Line:     15,
					EndLine:  15,
					Col:      13,
					EndCol:   29,
					Edits: []staticanalysis.Edit{
						{Line: 15, EndLine: 15, Col: 23, EndCol: 23, Replacement: "s"},
						{Line: 15, EndLine: 15, Col: 25, EndCol: 28, Replacement: ""},
					},
				},
			},
		},
		{
			name: "multibyte UTF-8 scalar-value columns converted to byte offsets",
			path: "src/foo.rs",
			sourceFiles: map[string]string{
				// Line 1: "🚨" is 1 rune, 4 UTF-8 bytes (+3 byte shift).
				//   `1u32 as u32` is rune cols 24..35 -> byte cols 27..38.
				// Line 2: "hé中🚨" adds 1+2+3 = +6 bytes.
				//   `return 0` is rune cols 18..26 -> byte cols 24..32.
				//   `;`        is rune cols 26..27 -> byte cols 32..33.
				"src/foo.rs": "let _y = \"🚨\"; let _z = 1u32 as u32;\nlet _a = \"hé中🚨\"; return 0;\n",
			},
			clippyTargets: defaultTargets,
			clippyOutputs: map[string][]clippyResult{
				"foo.clippy": {
					{
						Message: "casting integer literal to `u32` is unnecessary",
						Code:    clippyCode{Code: "clippy::unnecessary_cast"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName:    "../../src/foo.rs",
								Primary:     true,
								LineStart:   1,
								LineEnd:     1,
								ColumnStart: 24,
								ColumnEnd:   35,
							},
						},
						Children: []clippyResult{
							{
								Message: "try",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("1_u32"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               1,
										LineEnd:                 1,
										ColumnStart:             24,
										ColumnEnd:               35,
									},
								},
							},
						},
					},
					{
						Message: "unneeded `return` statement",
						Code:    clippyCode{Code: "clippy::needless_return"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName:    "../../src/foo.rs",
								Primary:     true,
								LineStart:   2,
								LineEnd:     2,
								ColumnStart: 18,
								ColumnEnd:   26,
							},
						},
						Children: []clippyResult{
							{
								Message: "remove `return`",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("0"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               2,
										LineEnd:                 2,
										ColumnStart:             18,
										ColumnEnd:               26,
									},
									{
										Primary:                 true,
										SuggestedReplacement:    new(""),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               2,
										LineEnd:                 2,
										ColumnStart:             26,
										ColumnEnd:               27,
									},
								},
							},
						},
					},
				},
			},
			expected: []*staticanalysis.Finding{
				{
					Message: strings.Join([]string{
						"casting integer literal to `u32` is unnecessary",
						"help: try: `1_u32`",
						"To reproduce locally, run `fx clippy -f src/foo.rs`",
					}, "\n\n"),
					Category: "Clippy/warning/unnecessary_cast",
					Path:     "src/foo.rs",
					Line:     1,
					EndLine:  1,
					Col:      27,
					EndCol:   38,
					Edits: []staticanalysis.Edit{
						{Line: 1, EndLine: 1, Col: 27, EndCol: 38, Replacement: "1_u32"},
					},
				},
				{
					Message: strings.Join([]string{
						"unneeded `return` statement",
						"help: remove `return`",
						"To reproduce locally, run `fx clippy -f src/foo.rs`",
					}, "\n\n"),
					Category: "Clippy/warning/needless_return",
					Path:     "src/foo.rs",
					Line:     2,
					EndLine:  2,
					Col:      24,
					EndCol:   32,
					Edits: []staticanalysis.Edit{
						{Line: 2, EndLine: 2, Col: 24, EndCol: 32, Replacement: "0"},
						{Line: 2, EndLine: 2, Col: 32, EndCol: 33, Replacement: ""},
					},
				},
			},
		},
		{
			name:          "multiple alternative MachineApplicable single-span suggestions on primary span use replacements",
			path:          "src/foo.rs",
			clippyTargets: defaultTargets,
			clippyOutputs: map[string][]clippyResult{
				"foo.clippy": {
					{
						Message: "deref on an immutable reference",
						Code:    clippyCode{Code: "clippy::borrow_deref_ref"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName:    "../../src/foo.rs",
								Primary:     true,
								LineStart:   11,
								LineEnd:     11,
								ColumnStart: 13,
								ColumnEnd:   16,
							},
						},
						Children: []clippyResult{
							{
								Message: "if you would like to reborrow, try removing `&*`",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("p"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               11,
										LineEnd:                 11,
										ColumnStart:             13,
										ColumnEnd:               16,
									},
								},
							},
							{
								Message: "if you would like to deref, try using `&**`",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("&**p"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               11,
										LineEnd:                 11,
										ColumnStart:             13,
										ColumnEnd:               16,
									},
								},
							},
						},
					},
				},
			},
			expected: []*staticanalysis.Finding{
				{
					Message: strings.Join([]string{
						"deref on an immutable reference",
						"help: if you would like to reborrow, try removing `&*`: `p`",
						"help: if you would like to deref, try using `&**`: `&**p`",
						"To reproduce locally, run `fx clippy -f src/foo.rs`",
					}, "\n\n"),
					Category:     "Clippy/warning/borrow_deref_ref",
					Path:         "src/foo.rs",
					Line:         11,
					EndLine:      11,
					Col:          13,
					EndCol:       16,
					Replacements: []string{"p", "&**p"},
				},
			},
		},
		{
			name:          "rejected alternative alongside valid alternative omits edits and replacements",
			path:          "src/foo.rs",
			clippyTargets: defaultTargets,
			clippyOutputs: map[string][]clippyResult{
				"foo.clippy": {
					{
						Message: "deref on an immutable reference",
						Code:    clippyCode{Code: "clippy::borrow_deref_ref"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName:    "../../src/foo.rs",
								Primary:     true,
								LineStart:   11,
								LineEnd:     11,
								ColumnStart: 13,
								ColumnEnd:   16,
							},
						},
						Children: []clippyResult{
							{
								Message: "if you would like to reborrow, try removing `&*`",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("p"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               11,
										LineEnd:                 11,
										ColumnStart:             13,
										ColumnEnd:               16,
									},
								},
							},
							{
								Message: "if you would like to deref, try using `&**`",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("&**p"),
										SuggestionApplicability: "MaybeIncorrect",
										FileName:                "../../src/foo.rs",
										LineStart:               11,
										LineEnd:                 11,
										ColumnStart:             13,
										ColumnEnd:               16,
									},
								},
							},
						},
					},
					{
						Message: "cross-file alternative suppresses surviving edit",
						Code:    clippyCode{Code: "clippy::mixed_alt"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName:    "../../src/foo.rs",
								Primary:     true,
								LineStart:   20,
								LineEnd:     20,
								ColumnStart: 1,
								ColumnEnd:   5,
							},
						},
						Children: []clippyResult{
							{
								Message: "change local call",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("bar()"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               20,
										LineEnd:                 20,
										ColumnStart:             1,
										ColumnEnd:               5,
									},
								},
							},
							{
								Message: "or change signature in other file",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("fn foo()"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/other.rs",
										LineStart:               1,
										LineEnd:                 1,
										ColumnStart:             1,
										ColumnEnd:               9,
									},
								},
							},
						},
					},
				},
			},
			expected: []*staticanalysis.Finding{
				{
					Message: strings.Join([]string{
						"deref on an immutable reference",
						"help: if you would like to reborrow, try removing `&*`: `p`",
						"help: if you would like to deref, try using `&**`: `&**p`",
						"To reproduce locally, run `fx clippy -f src/foo.rs`",
					}, "\n\n"),
					Category: "Clippy/warning/borrow_deref_ref",
					Path:     "src/foo.rs",
					Line:     11,
					EndLine:  11,
					Col:      13,
					EndCol:   16,
				},
				{
					Message: strings.Join([]string{
						"cross-file alternative suppresses surviving edit",
						"help: change local call: `bar()`",
						"help: or change signature in other file: `fn foo()`",
						"To reproduce locally, run `fx clippy -f src/foo.rs`",
					}, "\n\n"),
					Category: "Clippy/warning/mixed_alt",
					Path:     "src/foo.rs",
					Line:     20,
					EndLine:  20,
					Col:      1,
					EndCol:   5,
				},
			},
		},
		{
			name:          "multiple alternative suggestions not all matching primary span omit edits and replacements",
			path:          "src/foo.rs",
			clippyTargets: defaultTargets,
			clippyOutputs: map[string][]clippyResult{
				"foo.clippy": {
					{
						Message: "ambiguous lint",
						Code:    clippyCode{Code: "clippy::ambiguous"},
						Level:   "warning",
						Spans: []clippySpan{
							{
								FileName:    "../../src/foo.rs",
								Primary:     true,
								LineStart:   100,
								LineEnd:     100,
								ColumnStart: 14,
								ColumnEnd:   24,
							},
						},
						Children: []clippyResult{
							{
								Message: "try",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("123_u64"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               100,
										LineEnd:                 100,
										ColumnStart:             14,
										ColumnEnd:               24,
									},
								},
							},
							{
								Message: "or try",
								Level:   "help",
								Spans: []clippySpan{
									{
										Primary:                 true,
										SuggestedReplacement:    new("multiline\nreplacement"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               50,
										LineEnd:                 51,
										ColumnStart:             7,
										ColumnEnd:               2,
									},
									{
										Primary:                 true,
										SuggestedReplacement:    new("second_part_of_replacement"),
										SuggestionApplicability: "MachineApplicable",
										FileName:                "../../src/foo.rs",
										LineStart:               60,
										LineEnd:                 61,
										ColumnStart:             5,
										ColumnEnd:               6,
									},
								},
							},
						},
					},
				},
			},
			expected: []*staticanalysis.Finding{
				{
					Message: strings.Join([]string{
						"ambiguous lint",
						"help: try: `123_u64`",
						"help: or try",
						"To reproduce locally, run `fx clippy -f src/foo.rs`",
					}, "\n\n"),
					Category: "Clippy/warning/ambiguous",
					Path:     "src/foo.rs",
					Line:     100,
					EndLine:  100,
					Col:      14,
					EndCol:   24,
				},
			},
		},
		{
			name:          "rejected suggestions: cross-file, invalid spans, overlapping spans, non-MachineApplicable, no-ops",
			path:          "src/foo.rs",
			clippyTargets: defaultTargets,
			clippyOutputs: map[string][]clippyResult{
				"foo.clippy": {
					{
						Message: "cross-file suggestion",
						Code:    clippyCode{Code: "clippy::cross_file"},
						Level:   "warning",
						Spans: []clippySpan{
							{FileName: "../../src/foo.rs", Primary: true, LineStart: 1, LineEnd: 1, ColumnStart: 1, ColumnEnd: 5},
						},
						Children: []clippyResult{
							{
								Message: "edit both files",
								Level:   "help",
								Spans: []clippySpan{
									{Primary: true, SuggestedReplacement: new("a"), SuggestionApplicability: "MachineApplicable", FileName: "../../src/foo.rs", LineStart: 1, LineEnd: 1, ColumnStart: 1, ColumnEnd: 5},
									{Primary: true, SuggestedReplacement: new("b"), SuggestionApplicability: "MachineApplicable", FileName: "../../src/other.rs", LineStart: 2, LineEnd: 2, ColumnStart: 1, ColumnEnd: 5},
								},
							},
						},
					},
					{
						Message: "reversed columns",
						Code:    clippyCode{Code: "clippy::bad_cols"},
						Level:   "warning",
						Spans: []clippySpan{
							{FileName: "../../src/foo.rs", Primary: true, LineStart: 2, LineEnd: 2, ColumnStart: 10, ColumnEnd: 5},
						},
						Children: []clippyResult{
							{
								Message: "try",
								Level:   "help",
								Spans: []clippySpan{
									{Primary: true, SuggestedReplacement: new("x"), SuggestionApplicability: "MachineApplicable", FileName: "../../src/foo.rs", LineStart: 2, LineEnd: 2, ColumnStart: 10, ColumnEnd: 5},
								},
							},
						},
					},
					{
						Message: "overlapping edits",
						Code:    clippyCode{Code: "clippy::overlap"},
						Level:   "warning",
						Spans: []clippySpan{
							{FileName: "../../src/foo.rs", Primary: true, LineStart: 3, LineEnd: 3, ColumnStart: 1, ColumnEnd: 10},
						},
						Children: []clippyResult{
							{
								Message: "try overlapping",
								Level:   "help",
								Spans: []clippySpan{
									{Primary: true, SuggestedReplacement: new("a"), SuggestionApplicability: "MachineApplicable", FileName: "../../src/foo.rs", LineStart: 3, LineEnd: 3, ColumnStart: 1, ColumnEnd: 6},
									{Primary: true, SuggestedReplacement: new("b"), SuggestionApplicability: "MachineApplicable", FileName: "../../src/foo.rs", LineStart: 3, LineEnd: 3, ColumnStart: 5, ColumnEnd: 10},
								},
							},
						},
					},
					{
						Message: "duplicate zero-width insertions",
						Code:    clippyCode{Code: "clippy::dup_insert"},
						Level:   "warning",
						Spans: []clippySpan{
							{FileName: "../../src/foo.rs", Primary: true, LineStart: 4, LineEnd: 4, ColumnStart: 1, ColumnEnd: 5},
						},
						Children: []clippyResult{
							{
								Message: "try inserting twice",
								Level:   "help",
								Spans: []clippySpan{
									{Primary: true, SuggestedReplacement: new("("), SuggestionApplicability: "MachineApplicable", FileName: "../../src/foo.rs", LineStart: 4, LineEnd: 4, ColumnStart: 3, ColumnEnd: 3},
									{Primary: true, SuggestedReplacement: new("["), SuggestionApplicability: "MachineApplicable", FileName: "../../src/foo.rs", LineStart: 4, LineEnd: 4, ColumnStart: 3, ColumnEnd: 3},
								},
							},
						},
					},
					{
						Message: "the loop variable `i` is only used to index `v`",
						Code:    clippyCode{Code: "clippy::needless_range_loop"},
						Level:   "warning",
						Spans: []clippySpan{
							{FileName: "../../src/foo.rs", Primary: true, LineStart: 5, LineEnd: 5, ColumnStart: 14, ColumnEnd: 24},
						},
						Children: []clippyResult{
							{
								Message: "consider using an iterator",
								Level:   "help",
								Spans: []clippySpan{
									{Primary: true, SuggestedReplacement: new("<item>"), SuggestionApplicability: "HasPlaceholders", FileName: "../../src/foo.rs", LineStart: 5, LineEnd: 5, ColumnStart: 9, ColumnEnd: 10},
									{Primary: true, SuggestedReplacement: new("&v"), SuggestionApplicability: "HasPlaceholders", FileName: "../../src/foo.rs", LineStart: 5, LineEnd: 5, ColumnStart: 14, ColumnEnd: 24},
								},
							},
						},
					},
					{
						Message: "unused return value that must be used",
						Code:    clippyCode{Code: "unused_must_use"},
						Level:   "warning",
						Spans: []clippySpan{
							{FileName: "../../src/foo.rs", Primary: true, LineStart: 6, LineEnd: 6, ColumnStart: 5, ColumnEnd: 10},
						},
						Children: []clippyResult{
							{
								Message: "use `let _ = ...` to ignore the resulting value",
								Level:   "help",
								Spans: []clippySpan{
									{Primary: true, SuggestedReplacement: new("let _ = "), SuggestionApplicability: "MaybeIncorrect", FileName: "../../src/foo.rs", LineStart: 6, LineEnd: 6, ColumnStart: 5, ColumnEnd: 5},
								},
							},
						},
					},
					{
						Message: "writing `&String` instead of `&str` involves a new object where a slice will do",
						Code:    clippyCode{Code: "clippy::ptr_arg"},
						Level:   "warning",
						Spans: []clippySpan{
							{FileName: "../../src/foo.rs", Primary: true, LineStart: 7, LineEnd: 7, ColumnStart: 14, ColumnEnd: 21},
						},
						Children: []clippyResult{
							{
								Message: "change this to",
								Level:   "help",
								Spans: []clippySpan{
									{Primary: true, SuggestedReplacement: new("&str"), SuggestionApplicability: "Unspecified", FileName: "../../src/foo.rs", LineStart: 7, LineEnd: 7, ColumnStart: 14, ColumnEnd: 21},
								},
							},
						},
					},
					{
						Message: "missing applicability",
						Code:    clippyCode{Code: "clippy::no_applicability"},
						Level:   "warning",
						Spans: []clippySpan{
							{FileName: "../../src/foo.rs", Primary: true, LineStart: 8, LineEnd: 8, ColumnStart: 1, ColumnEnd: 5},
						},
						Children: []clippyResult{
							{
								Message: "try",
								Level:   "help",
								Spans: []clippySpan{
									{Primary: true, SuggestedReplacement: new("foo"), FileName: "../../src/foo.rs", LineStart: 8, LineEnd: 8, ColumnStart: 1, ColumnEnd: 5},
								},
							},
						},
					},
					{
						Message: "zero-width empty no-op",
						Code:    clippyCode{Code: "clippy::noop"},
						Level:   "warning",
						Spans: []clippySpan{
							{FileName: "../../src/foo.rs", Primary: true, LineStart: 9, LineEnd: 9, ColumnStart: 1, ColumnEnd: 5},
						},
						Children: []clippyResult{
							{
								Message: "do nothing",
								Level:   "help",
								Spans: []clippySpan{
									{Primary: true, SuggestedReplacement: new(""), SuggestionApplicability: "MachineApplicable", FileName: "../../src/foo.rs", LineStart: 9, LineEnd: 9, ColumnStart: 3, ColumnEnd: 3},
								},
							},
						},
					},
					{
						Message: "single-span placeholder still renders inline help",
						Code:    clippyCode{Code: "clippy::placeholder_single"},
						Level:   "warning",
						Spans: []clippySpan{
							{FileName: "../../src/foo.rs", Primary: true, LineStart: 10, LineEnd: 10, ColumnStart: 1, ColumnEnd: 5},
						},
						Children: []clippyResult{
							{
								Message: "try",
								Level:   "help",
								Spans: []clippySpan{
									{Primary: true, SuggestedReplacement: new("foo(/* ... */)"), SuggestionApplicability: "HasPlaceholders", FileName: "../../src/foo.rs", LineStart: 10, LineEnd: 10, ColumnStart: 1, ColumnEnd: 5},
								},
							},
						},
					},
				},
			},
			expected: []*staticanalysis.Finding{
				{
					Message:  "cross-file suggestion\n\nhelp: edit both files\n\nTo reproduce locally, run `fx clippy -f src/foo.rs`",
					Category: "Clippy/warning/cross_file",
					Path:     "src/foo.rs",
					Line:     1, EndLine: 1, Col: 1, EndCol: 5,
				},
				{
					Message:  "reversed columns\n\nhelp: try: `x`\n\nTo reproduce locally, run `fx clippy -f src/foo.rs`",
					Category: "Clippy/warning/bad_cols",
					Path:     "src/foo.rs",
					Line:     2, EndLine: 2, Col: 10, EndCol: 5,
				},
				{
					Message:  "overlapping edits\n\nhelp: try overlapping\n\nTo reproduce locally, run `fx clippy -f src/foo.rs`",
					Category: "Clippy/warning/overlap",
					Path:     "src/foo.rs",
					Line:     3, EndLine: 3, Col: 1, EndCol: 10,
				},
				{
					Message:  "duplicate zero-width insertions\n\nhelp: try inserting twice\n\nTo reproduce locally, run `fx clippy -f src/foo.rs`",
					Category: "Clippy/warning/dup_insert",
					Path:     "src/foo.rs",
					Line:     4, EndLine: 4, Col: 1, EndCol: 5,
				},
				{
					Message:  "the loop variable `i` is only used to index `v`\n\nhelp: consider using an iterator\n\nTo reproduce locally, run `fx clippy -f src/foo.rs`",
					Category: "Clippy/warning/needless_range_loop",
					Path:     "src/foo.rs",
					Line:     5, EndLine: 5, Col: 14, EndCol: 24,
				},
				{
					Message:  "unused return value that must be used\n\nhelp: use `let _ = ...` to ignore the resulting value: `let _ = `\n\nTo reproduce locally, run `fx clippy -f src/foo.rs`",
					Category: "Clippy/warning/unused_must_use",
					Path:     "src/foo.rs",
					Line:     6, EndLine: 6, Col: 5, EndCol: 10,
				},
				{
					Message:  "writing `&String` instead of `&str` involves a new object where a slice will do\n\nhelp: change this to: `&str`\n\nTo reproduce locally, run `fx clippy -f src/foo.rs`",
					Category: "Clippy/warning/ptr_arg",
					Path:     "src/foo.rs",
					Line:     7, EndLine: 7, Col: 14, EndCol: 21,
				},
				{
					Message:  "missing applicability\n\nhelp: try: `foo`\n\nTo reproduce locally, run `fx clippy -f src/foo.rs`",
					Category: "Clippy/warning/no_applicability",
					Path:     "src/foo.rs",
					Line:     8, EndLine: 8, Col: 1, EndCol: 5,
				},
				{
					Message:  "zero-width empty no-op\n\nhelp: do nothing\n\nTo reproduce locally, run `fx clippy -f src/foo.rs`",
					Category: "Clippy/warning/noop",
					Path:     "src/foo.rs",
					Line:     9, EndLine: 9, Col: 1, EndCol: 5,
				},
				{
					Message:  "single-span placeholder still renders inline help\n\nhelp: try: `foo(/* ... */)`\n\nTo reproduce locally, run `fx clippy -f src/foo.rs`",
					Category: "Clippy/warning/placeholder_single",
					Path:     "src/foo.rs",
					Line:     10, EndLine: 10, Col: 1, EndCol: 5,
				},
			},
		},
		{
			name:          "multiline single-span suggestion omits inline code from message",
			path:          "src/foo.rs",
			clippyTargets: defaultTargets,
			clippyOutputs: map[string][]clippyResult{
				"foo.clippy": {
					{
						Message: "simplify expression",
						Code:    clippyCode{Code: "clippy::simplify"},
						Level:   "warning",
						Spans: []clippySpan{
							{FileName: "../../src/foo.rs", Primary: true, LineStart: 10, LineEnd: 12, ColumnStart: 5, ColumnEnd: 6},
						},
						Children: []clippyResult{
							{
								Message: "try",
								Level:   "help",
								Spans: []clippySpan{
									{Primary: true, SuggestedReplacement: new("foo(\n    bar,\n)"), SuggestionApplicability: "MachineApplicable", FileName: "../../src/foo.rs", LineStart: 10, LineEnd: 12, ColumnStart: 5, ColumnEnd: 6},
								},
							},
						},
					},
				},
			},
			expected: []*staticanalysis.Finding{
				{
					Message:  "simplify expression\n\nhelp: try\n\nTo reproduce locally, run `fx clippy -f src/foo.rs`",
					Category: "Clippy/warning/simplify",
					Path:     "src/foo.rs",
					Line:     10, EndLine: 12, Col: 5, EndCol: 6,
					Edits: []staticanalysis.Edit{
						{Line: 10, EndLine: 12, Col: 5, EndCol: 6, Replacement: "foo(\n    bar,\n)"},
					},
				},
			},
		},
		{
			name:          "file with empty clippy output",
			path:          "src/foo.rs",
			clippyTargets: defaultTargets,
			clippyOutputs: map[string][]clippyResult{
				"foo.clippy": nil,
			},
			expected: nil,
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			checkoutDir := t.TempDir()
			buildDir := filepath.Join(checkoutDir, "out", "testing")
			if err := os.MkdirAll(buildDir, 0o700); err != nil {
				t.Fatal(err)
			}

			for relPath, content := range test.sourceFiles {
				absPath := filepath.Join(checkoutDir, relPath)
				if err := os.MkdirAll(filepath.Dir(absPath), 0o700); err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(absPath, []byte(content), 0o600); err != nil {
					t.Fatal(err)
				}
			}

			analyzer := clippyReporter{
				checkoutDir:   checkoutDir,
				buildDir:      buildDir,
				clippyTargets: test.clippyTargets,
			}

			for path, results := range test.clippyOutputs {
				f, err := os.Create(filepath.Join(buildDir, path))
				if err != nil {
					t.Fatal(err)
				}
				enc := json.NewEncoder(f)
				for _, result := range results {
					// Encode() automatically appends a newline, so the file will be in JSON
					// lines format.
					if err := enc.Encode(result); err != nil {
						t.Fatal(err)
					}
				}
				if err := f.Close(); err != nil {
					t.Fatal(err)
				}
			}

			findings, err := analyzer.report(context.Background(), test.path)
			if err != nil {
				t.Fatal(err)
			}
			if diff := cmp.Diff(test.expected, findings, cmpopts.EquateEmpty()); diff != "" {
				t.Errorf("clippy analyzer diff (-want +got):\n%s", diff)
			}
		})
	}
}

func TestClippyReporterStaleOutput(t *testing.T) {
	now := time.Now().Truncate(time.Second)

	tests := []struct {
		name        string
		sourceMtime time.Time
		outputMtime time.Time
		expectSkip  bool
	}{
		{
			name:        "source newer than clippy output skips stale findings",
			sourceMtime: now,
			outputMtime: now.Add(-time.Minute),
			expectSkip:  true,
		},
		{
			name:        "source same mtime as clippy output reports findings",
			sourceMtime: now,
			outputMtime: now,
			expectSkip:  false,
		},
		{
			name:        "source older than clippy output reports findings",
			sourceMtime: now.Add(-time.Minute),
			outputMtime: now,
			expectSkip:  false,
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			checkoutDir := t.TempDir()
			buildDir := filepath.Join(checkoutDir, "out", "testing")
			if err := os.MkdirAll(buildDir, 0o700); err != nil {
				t.Fatal(err)
			}

			sourcePath := filepath.Join(checkoutDir, "src", "foo.rs")
			if err := os.MkdirAll(filepath.Dir(sourcePath), 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(sourcePath, []byte("let _x = 123 as u64;\n"), 0o600); err != nil {
				t.Fatal(err)
			}

			outputPath := filepath.Join(buildDir, "foo.clippy")
			result := clippyResult{
				Message: "casting integer literal to `u64` is unnecessary",
				Code:    clippyCode{Code: "clippy::unnecessary_cast"},
				Level:   "warning",
				Spans: []clippySpan{
					{
						FileName:    "../../src/foo.rs",
						Primary:     true,
						LineStart:   1,
						LineEnd:     1,
						ColumnStart: 10,
						ColumnEnd:   20,
					},
				},
				Children: []clippyResult{
					{
						Message: "try",
						Level:   "help",
						Spans: []clippySpan{
							{
								Primary:                 true,
								SuggestedReplacement:    new("123_u64"),
								SuggestionApplicability: "MachineApplicable",
								FileName:                "../../src/foo.rs",
								LineStart:               1,
								LineEnd:                 1,
								ColumnStart:             10,
								ColumnEnd:               20,
							},
						},
					},
				},
			}
			f, err := os.Create(outputPath)
			if err != nil {
				t.Fatal(err)
			}
			if err := json.NewEncoder(f).Encode(result); err != nil {
				t.Fatal(err)
			}
			if err := f.Close(); err != nil {
				t.Fatal(err)
			}

			if err := os.Chtimes(sourcePath, test.sourceMtime, test.sourceMtime); err != nil {
				t.Fatal(err)
			}
			if err := os.Chtimes(outputPath, test.outputMtime, test.outputMtime); err != nil {
				t.Fatal(err)
			}

			analyzer := clippyReporter{
				checkoutDir: checkoutDir,
				buildDir:    buildDir,
				clippyTargets: []build.ClippyTarget{
					{
						Output:  "foo.clippy",
						Sources: []string{"../../src/foo.rs"},
					},
				},
			}

			findings, err := analyzer.report(context.Background(), "src/foo.rs")
			if err != nil {
				t.Fatal(err)
			}
			var expected []*staticanalysis.Finding
			if !test.expectSkip {
				expected = []*staticanalysis.Finding{
					{
						Category: "Clippy/warning/unnecessary_cast",
						Message: strings.Join([]string{
							"casting integer literal to `u64` is unnecessary",
							"help: try: `123_u64`",
							"To reproduce locally, run `fx clippy -f src/foo.rs`",
						}, "\n\n"),
						Path:    "src/foo.rs",
						Line:    1,
						EndLine: 1,
						Col:     10,
						EndCol:  20,
						Edits: []staticanalysis.Edit{
							{Line: 1, EndLine: 1, Col: 10, EndCol: 20, Replacement: "123_u64"},
						},
					},
				}
			}
			if diff := cmp.Diff(expected, findings, cmpopts.EquateEmpty()); diff != "" {
				t.Errorf("clippy analyzer diff (-want +got):\n%s", diff)
			}
		})
	}
}
