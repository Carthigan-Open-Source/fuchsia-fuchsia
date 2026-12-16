// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
)

func TestSanitizerExtraOptionsConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "basic host sanitizer_extra_options",
			bazel: `load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/config/sanitizers:sanitizer_extra_options.bzl", "sanitizer_extra_options")

sanitizer_extra_options(
    name = "asan_dont_use_sigaltstack",
    args = ["use_sigaltstack=0"],
    sanitizer = "asan",
    target_compatible_with = HOST_OS_CONSTRAINTS,
    variant_tags = ["asan"],
)
`,
			wantGN: `if (is_host) {
	sanitizer_extra_options("asan_dont_use_sigaltstack") {
		args = [
			"use_sigaltstack=0",
		]
		sanitizer = "asan"
		tags = [
			"asan",
		]
	}
}`,
		},
		{
			name: "with deps, visibility, testonly, and Bazel tags",
			bazel: `sanitizer_extra_options(
    name = "extra_opts",
    testonly = True,
    args = [
        "quarantine_size_mb=64",
        "verbosity=2",
    ],
    sanitizer = "asan",
    tags = ["manual"],
    variant_tags = [
        "asan",
        "hwasan",
    ],
    visibility = ["//src/developer/ffx:__subpackages__"],
    deps = [
        ":base_opts",
        "//src/foo:bar",
    ],
)
`,
			wantGN: `sanitizer_extra_options("extra_opts") {
	testonly = true
	args = [
		"quarantine_size_mb=64",
		"verbosity=2",
	]
	sanitizer = "asan"
	tags = [
		"asan",
		"hwasan",
	]
	visibility = [
		":*",
		"//src/developer/ffx/*",
	]
	deps = [
		":base_opts",
		"//src/foo:bar",
	]
}`,
		},
		{
			name: "variant_tags with raw_overwrite",
			bazel: `sanitizer_extra_options(
    name = "custom_tags",
    args = ["detect_leaks=0"],
    sanitizer = "lsan",
    variant_tags = [],  # @bazel2gn:raw_overwrite:[ "lsan" ]
)
`,
			wantGN: `sanitizer_extra_options("custom_tags") {
	args = [
		"detect_leaks=0",
	]
	sanitizer = "lsan"
	tags = [ "lsan" ]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			gotLines, err := FileToGN(f)
			if err != nil {
				t.Fatalf("FileToGN failed: %v", err)
			}
			gotGN := strings.Join(gotLines, "\n")
			if diff := cmp.Diff(tc.wantGN, gotGN); diff != "" {
				t.Errorf("GN output mismatch (-want +got):\n%s", diff)
			}
		})
	}
}

func TestSanitizerExtraOptionsConversionErrors(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			name: "missing variant_tags",
			bazel: `sanitizer_extra_options(
    name = "unconditional",
    args = ["detect_leaks=0"],
    sanitizer = "lsan",
)
`,
			wantErr: `sanitizer_extra_options("unconditional"): missing ` + "`variant_tags`",
		},
		{
			name: "empty variant_tags",
			bazel: `sanitizer_extra_options(
    name = "empty_tags",
    args = ["detect_leaks=0"],
    sanitizer = "lsan",
    variant_tags = [],
)
`,
			wantErr: `sanitizer_extra_options("empty_tags"): ` + "`variant_tags`" + ` must be non-empty`,
		},
		{
			name: "skipped variant_tags",
			bazel: `sanitizer_extra_options(
    name = "skipped_tags",
    args = ["detect_leaks=0"],
    sanitizer = "lsan",
    # @bazel2gn:skip
    variant_tags = ["lsan"],
)
`,
			wantErr: `sanitizer_extra_options("skipped_tags"): missing ` + "`variant_tags`",
		},
		{
			name: "all variant_tags elements skipped",
			bazel: `sanitizer_extra_options(
    name = "all_elems_skipped",
    args = ["detect_leaks=0"],
    sanitizer = "lsan",
    variant_tags = [
        "lsan",  # @bazel2gn:skip
    ],
)
`,
			wantErr: `sanitizer_extra_options("all_elems_skipped"): ` + "`variant_tags`" + ` must be non-empty`,
		},
		{
			name: "non-list variant_tags",
			bazel: `_TAGS = ["asan"]

sanitizer_extra_options(
    name = "var_tags",
    args = ["use_sigaltstack=0"],
    sanitizer = "asan",
    variant_tags = _TAGS,
)
`,
			wantErr: `sanitizer_extra_options("var_tags"): ` + "`variant_tags`" + ` must be a non-empty list literal`,
		},
		{
			name: "unsupported features attribute",
			bazel: `sanitizer_extra_options(
    name = "with_features",
    args = ["use_sigaltstack=0"],
    features = ["-foo"],
    sanitizer = "asan",
    variant_tags = ["asan"],
)
`,
			wantErr: `bazel2gn doesn't support attribute "features" of sanitizer_extra_options`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			_, err = FileToGN(f)
			if err == nil {
				t.Fatalf("FileToGN succeeded, want error containing %q", tc.wantErr)
			}
			if !strings.Contains(err.Error(), tc.wantErr) {
				t.Errorf("FileToGN error = %q, want it to contain %q", err, tc.wantErr)
			}
		})
	}
}
