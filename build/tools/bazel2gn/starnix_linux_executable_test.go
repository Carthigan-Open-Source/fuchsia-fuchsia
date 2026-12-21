// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
)

func TestStarnixLinuxExecutableConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "output_name",
			bazel: `load("//src/starnix/build:starnix_linux_executable.bzl", "starnix_linux_executable")

starnix_linux_executable(
    name = "starnix_proc_bin",
    srcs = ["starnix_proc.cc"],
    output_name = "starnix_proc",
)`,
			wantGN: `starnix_linux_executable("starnix_proc_bin") {
	sources = [
		"starnix_proc.cc",
	]
	output_name = "starnix_proc"
}`,
		},
		{
			name: "select, linkopts, visibility, and raw_attribute",
			bazel: `load("//src/starnix/build:starnix_linux_executable.bzl", "starnix_linux_executable")

# GN target omits tool_paths.json entry.
# @bazel2gn:raw_attribute:emit_tool_path = false
starnix_linux_executable(
    name = "hello_starnix_bin",
    srcs = select({
        "@platforms//cpu:x86_64": ["hello_x64.S"],
        "@platforms//cpu:arm64": ["hello_aarch64.S"],
        "@platforms//cpu:riscv64": ["hello_riscv64.S"],
    }),
    disable_syslog_backend = True,
    linkopts = [
        "-nostdlib",
        "-static",
    ],
    output_name = "hello_starnix",
    visibility = ["//src/starnix/kernel/core:__pkg__"],
)`,
			wantGN: `starnix_linux_executable("hello_starnix_bin") {
	if (current_cpu == "x64") {
		sources = [
			"hello_x64.S",
		]
	} else if (current_cpu == "arm64") {
		sources = [
			"hello_aarch64.S",
		]
	} else if (current_cpu == "riscv64") {
		sources = [
			"hello_riscv64.S",
		]
	}
	disable_syslog_backend = true
	ldflags = [
		"-nostdlib",
		"-static",
	]
	output_name = "hello_starnix"
	visibility = [
		":*",
		"//src/starnix/kernel/core:*",
	]
	emit_tool_path = false
}`,
		},
		{
			name: "build_flags, copts, disable_build_flags, and deps",
			bazel: `load("//src/starnix/build:starnix_linux_executable.bzl", "starnix_linux_executable")

starnix_linux_executable(
    name = "client_bin",
    testonly = True,
    srcs = ["client.cc"],
    build_flags = ["//build/config:all_source"],
    copts = ["-Wno-conversion"],
    disable_build_flags = ["//build/config/linux:default-pie"],
    deps = ["//src/lib/fxl"],
)`,
			wantGN: `starnix_linux_executable("client_bin") {
	testonly = true
	sources = [
		"client.cc",
	]
	configs += [
		"//build/config:all_source",
	]
	configs += [
		"//build/config:Wno-conversion",
	]
	remove_configs = [
		"//build/config/linux:default-pie",
	]
	deps = [
		"//src/lib/fxl",
	]
}`,
		},
		{
			name: "srcs consuming a copy_file output",
			bazel: `load("//src/starnix/build:starnix_linux_executable.bzl", "starnix_linux_executable")

copy_file(
    name = "copy_config",
    src = "config.h.linux",
    out = "config.h",
)

starnix_linux_executable(
    name = "client_bin",
    srcs = [
        "client.cc",
        ":copy_config",
    ],
    deps = ["//src/lib/fxl"],
)`,
			wantGN: `copy("copy_config") {
	sources = [
		"config.h.linux",
	]
	outputs = [
		"$target_gen_dir/config.h",
	]
}
starnix_linux_executable("client_bin") {
	sources = [
		"client.cc",
		"$target_gen_dir/config.h",
	]
	deps = [
		"//src/lib/fxl",
		":copy_config",
	]
}`,
		},
		{
			name: "skipped target_compatible_with",
			bazel: `load("//src/starnix/build:starnix_linux_executable.bzl", "starnix_linux_executable")

starnix_linux_executable(
    name = "hello_linux",
    srcs = ["hello_linux.cc"],
    # Only restricted in Bazel.
    # @bazel2gn:skip
    target_compatible_with = ["@platforms//cpu:x86_64"],
)`,
			wantGN: `starnix_linux_executable("hello_linux") {
	sources = [
		"hello_linux.cc",
	]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			gotLines, err := FileToGNForPackage(f, "src/starnix/examples/hello_starnix")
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

func TestStarnixLinuxExecutableConversionErrors(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			// The GN template must be defined in both the Fuchsia and Linux
			// toolchains, so it can't be wrapped in `if (...)`.
			name: "target_compatible_with",
			bazel: `starnix_linux_executable(
    name = "hello_linux",
    srcs = ["hello_linux.cc"],
    target_compatible_with = ["@platforms//os:fuchsia"],
)`,
			wantErr: `doesn't support attribute "target_compatible_with" of starnix_linux_executable`,
		},
		{
			// The GN template always excludes "instrumented", and no other tags.
			name: "exclude_toolchain_tags",
			bazel: `starnix_linux_executable(
    name = "hello_linux",
    srcs = ["hello_linux.cc"],
    exclude_toolchain_tags = ["asan"],
)`,
			wantErr: "exclude_toolchain_tags is not supported on starnix_linux_executable",
		},
		{
			// The Bazel macro doesn't accept `disable_instrumentation` either.
			name: "disable_instrumentation",
			bazel: `starnix_linux_executable(
    name = "hello_linux",
    srcs = ["hello_linux.cc"],
    disable_instrumentation = True,
)`,
			wantErr: "disable_instrumentation is not supported on starnix_linux_executable",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			_, err = FileToGNForPackage(f, "src/starnix/examples/hello_starnix")
			if err == nil {
				t.Fatalf("expected error containing %q, got nil", tc.wantErr)
			}
			if !strings.Contains(err.Error(), tc.wantErr) {
				t.Errorf("error %q does not contain %q", err.Error(), tc.wantErr)
			}
		})
	}
}
