// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
)

func TestHwregAsmHeaderConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "basic header with consumer",
			bazel: `load("//build/bazel/rules/cc:fx_cc_test_binary.bzl", "fx_cc_test_binary")
load("//zircon/system/ulib/hwreg:hwreg_asm_header.bzl", "hwreg_asm_header")

hwreg_asm_header(
    name = "test-header",
    testonly = True,
    srcs = ["test-header.cc"],
    output_name = "test/reg32.h",
    visibility = [":__pkg__"],
)

fx_cc_test_binary(
    name = "hwreg-asm-header-test",
    srcs = ["test-header-test.cc"],
    deps = [
        ":test-header",
        "//src/sys/testing/elftest",
    ],
)`,
			wantGN: `hwreg_asm_header("test-header") {
	testonly = true
	sources = [
		"test-header.cc",
	]
	output_name = "test/reg32.h"
	visibility = [
		":*",
	]
}
cc_test_executable("hwreg-asm-header-test") {
	sources = [
		"test-header-test.cc",
	]
	deps = [
		":test-header",
		"//src/sys/testing/elftest",
	]
	testonly = true
	emit_tool_path = false
}`,
		},
		{
			name: "includes, defines, deps, data, and linkopts",
			bazel: `load("//zircon/system/ulib/hwreg:hwreg_asm_header.bzl", "hwreg_asm_header")

hwreg_asm_header(
    name = "custom-regs",
    srcs = ["gen.cc"],
    data = [":testdata"],
    defines = ["ENABLE_EXTRA=1"],
    includes = [
        "custom_inc",
        "../include",
    ],
    linkopts = ["-Wl,--as-needed"],
    output_name = "lib/arch/asm.h",
    deps = [":gen_helper"],
)`,
			wantGN: `hwreg_asm_header("custom-regs") {
	sources = [
		"gen.cc",
	]
	data_deps = [
		":testdata",
	]
	defines = [
		"ENABLE_EXTRA=1",
	]
	include_dirs = [
		"custom_inc",
		"../include",
	]
	ldflags = [
		"-Wl,--as-needed",
	]
	output_name = "lib/arch/asm.h"
	deps = [
		":gen_helper",
	]
}`,
		},
		{
			name: "select deps",
			bazel: `load("//zircon/system/ulib/hwreg:hwreg_asm_header.bzl", "hwreg_asm_header")

hwreg_asm_header(
    name = "select-deps-asm",
    srcs = ["gen-asm.cc"],
    output_name = "phys/linuxboot-asm.h",
    deps = select({
        "@platforms//os:fuchsia": [":fuchsia_only_dep"],
        "//conditions:default": [":common_dep"],
    }),
)`,
			wantGN: `hwreg_asm_header("select-deps-asm") {
	sources = [
		"gen-asm.cc",
	]
	output_name = "phys/linuxboot-asm.h"
	if (is_fuchsia) {
		deps = [
			":fuchsia_only_dep",
		]
	} else {
		deps = [
			":common_dep",
		]
	}
}`,
		},
		{
			name: "raw_attribute fallback for output_name and sources",
			bazel: `load("//zircon/system/ulib/hwreg:hwreg_asm_header.bzl", "hwreg_asm_header")

# @bazel2gn:raw_attribute:output_name = "raw.h"
# @bazel2gn:raw_attribute:sources = [ "raw.cc" ]
hwreg_asm_header(
    name = "raw-header",
)`,
			wantGN: `hwreg_asm_header("raw-header") {
	output_name = "raw.h"
	sources = [ "raw.cc" ]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			gotLines, err := FileToGNForPackage(f, "zircon/system/ulib/hwreg/test/asm")
			if err != nil {
				t.Fatalf("FileToGNForPackage failed: %v", err)
			}
			gotGN := strings.Join(gotLines, "\n")
			if diff := cmp.Diff(tc.wantGN, gotGN); diff != "" {
				t.Errorf("GN output mismatch (-want +got):\n%s\nBazel:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestHwregAsmHeaderConversionErrors(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			name: "missing output_name",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
)`,
			wantErr: "missing `output_name` attribute in hwreg_asm_header",
		},
		{
			name: "missing srcs",
			bazel: `hwreg_asm_header(
    name = "foo",
    output_name = "foo.h",
)`,
			wantErr: "missing `srcs` attribute in hwreg_asm_header",
		},
		{
			name: "empty output_name",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    output_name = "",
)`,
			wantErr: "`output_name` must not be empty",
		},
		{
			name: "leading slash output_name",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    output_name = "/foo.h",
)`,
			wantErr: "without leading or trailing '/'",
		},
		{
			name: "trailing slash output_name",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    output_name = "foo/",
)`,
			wantErr: "without leading or trailing '/'",
		},
		{
			name: "backslash in output_name",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    output_name = "dir\\foo.h",
)`,
			wantErr: "must use '/' separators",
		},
		{
			name: "dotdot segment in output_name",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    output_name = "../foo.h",
)`,
			wantErr: "must be a normalized relative path",
		},
		{
			name: "empty path segment in output_name",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    output_name = "a//b.h",
)`,
			wantErr: "must be a normalized relative path",
		},
		{
			name: "non-literal output_name",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    output_name = select({
        "@platforms//os:fuchsia": "a.h",
        "//conditions:default": "b.h",
    }),
)`,
			wantErr: "hwreg_asm_header `output_name` must be a string literal",
		},
		{
			name: "conflicting output_name and raw_attribute",
			bazel: `# @bazel2gn:raw_attribute:output_name = "raw.h"
hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    output_name = "foo.h",
)`,
			wantErr: "sets both output_name and a `# @bazel2gn:raw_attribute:output_name` annotation",
		},
		{
			name: "unsupported local_defines / conlyopts / additional_linker_inputs",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    output_name = "foo.h",
    additional_linker_inputs = ["foo.ld"],
)`,
			wantErr: `doesn't support attribute "additional_linker_inputs"`,
		},
		{
			name: "unsupported cxxopts",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    output_name = "foo.h",
    cxxopts = ["-fno-exceptions"],
)`,
			wantErr: `doesn't support attribute "cxxopts"`,
		},
		{
			name: "unsupported transitive_features",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    output_name = "foo.h",
    transitive_features = ["-asan"],
)`,
			wantErr: `doesn't support attribute "transitive_features"`,
		},
		{
			name: "unsupported target_compatible_with (x86-asm)",
			bazel: `hwreg_asm_header(
    name = "x86-asm",
    srcs = ["gen-x86-asm.cc"],
    output_name = "phys/linuxboot-asm.h",
    target_compatible_with = ["@platforms//cpu:x86_64"],
)`,
			wantErr: `doesn't support attribute "target_compatible_with"`,
		},
		{
			name: "unsupported copts",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    copts = ["-Wno-conversion"],
    output_name = "foo.h",
)`,
			wantErr: `doesn't support attribute "copts"`,
		},
		{
			name: "unsupported build_flags",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    build_flags = ["//build/config:all_source"],
    output_name = "foo.h",
)`,
			wantErr: `doesn't support attribute "build_flags"`,
		},
		{
			name: "unsupported disable_build_flags",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    disable_build_flags = ["//build/config:default_include_dirs"],
    output_name = "foo.h",
)`,
			wantErr: `doesn't support attribute "disable_build_flags"`,
		},
		{
			name: "unsupported exclude_toolchain_tags",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    exclude_toolchain_tags = ["asan"],
    output_name = "foo.h",
)`,
			wantErr: "exclude_toolchain_tags is not supported on hwreg_asm_header",
		},
		{
			name: "unsupported disable_instrumentation",
			bazel: `hwreg_asm_header(
    name = "foo",
    srcs = ["foo.cc"],
    disable_instrumentation = True,
    output_name = "foo.h",
)`,
			wantErr: "disable_instrumentation is not supported on hwreg_asm_header",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			_, err = FileToGNForPackage(f, "zircon/system/ulib/hwreg/test/asm")
			if err == nil {
				t.Fatalf("expected error containing %q, got nil", tc.wantErr)
			}
			if !strings.Contains(err.Error(), tc.wantErr) {
				t.Errorf("error %q does not contain %q", err.Error(), tc.wantErr)
			}
		})
	}
}
