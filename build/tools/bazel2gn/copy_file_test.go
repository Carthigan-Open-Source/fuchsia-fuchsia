// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn_test

import (
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
	"go.fuchsia.dev/fuchsia/build/tools/bazel2gn"
)

func TestCopyFileToGN(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "basic copy_file with common attributes",
			bazel: `copy_file(
	name = "json_appendix",
	testonly = True,
	src = "//build/drivers:FHCP.json",
	out = "sub/fhcp_appendix.json",
	allow_symlink = False,
	is_executable = False,
	tags = ["manual"],
	target_compatible_with = HOST_OS_CONSTRAINTS,
	visibility = ["//src/devices:__pkg__"],
)`,
			wantGN: `if (is_host) {
	copy("json_appendix") {
		testonly = true
		sources = [
			"//build/drivers/FHCP.json",
		]
		outputs = [
			"$target_gen_dir/sub/fhcp_appendix.json",
		]
		visibility = [
			":*",
			"//src/devices:*",
		]
	}
}`,
		},
		{
			name: "select on src",
			bazel: `copy_file(
	name = "copy_config",
	src = select({
		"@platforms//os:fuchsia": "config.h.fuchsia",
		"@platforms//os:linux": "config.h.linux",
	}),
	out = "config.h",
)`,
			wantGN: `copy("copy_config") {
	if (is_fuchsia) {
		sources = [
			"config.h.fuchsia",
		]
	} else if (is_linux) {
		sources = [
			"config.h.linux",
		]
	}
	outputs = [
		"$target_gen_dir/config.h",
	]
}`,
		},
		{
			name: "path_overwrite and raw_attribute on copy_file",
			bazel: `# @bazel2gn:raw_attribute:deps = [ ":perf_analyze_bin" ]
copy_file(
	name = "copy_perf_analyze",
	src = ":perf_analyze_bin",  # @bazel2gn:path_overwrite:$target_out_dir/perf-analyze.pyz
	out = "perf-analyze",  # @bazel2gn:path_overwrite:$root_out_dir/perf-analyze
)`,
			wantGN: `copy("copy_perf_analyze") {
	sources = [
		"$target_out_dir/perf-analyze.pyz",
	]
	outputs = [
		"$root_out_dir/perf-analyze",
	]
	deps = [ ":perf_analyze_bin" ]
}`,
		},
		{
			name: "consumed by resource via target label and output path",
			bazel: `copy_file(
	name = "stage_cfg",
	src = "src/cfg.json",
	out = "gen/cfg.json",
)

resource(
	name = "res_by_target",
	src = ":stage_cfg",
	dest = "data/cfg1.json",
)

resource(
	name = "res_by_out",
	src = ":gen/cfg.json",
	dest = "data/cfg2.json",
)`,
			wantGN: `copy("stage_cfg") {
	sources = [
		"src/cfg.json",
	]
	outputs = [
		"$target_gen_dir/gen/cfg.json",
	]
}
resource("res_by_target") {
	sources = [
		"$target_gen_dir/gen/cfg.json",
	]
	outputs = [
		"data/cfg1.json",
	]
	deps = [
		":stage_cfg",
	]
}
resource("res_by_out") {
	sources = [
		"$target_gen_dir/gen/cfg.json",
	]
	outputs = [
		"data/cfg2.json",
	]
	deps = [
		":stage_cfg",
	]
}`,
		},
		{
			name: "chained with compiled_action and copy_file",
			bazel: `compiled_action(
	name = "gen_raw",
	outs = ["raw.json"],
	args = ["$(location :raw.json)"],
	tool = ":gen_tool",
)

copy_file(
	name = "copy_raw",
	src = ":gen_raw",
	out = "copied.json",
)

compiled_action(
	name = "consume_copied",
	srcs = [":copied.json"],
	outs = ["final.json"],
	args = [
		"--in",
		"$(location :copied.json)",
		"--out",
		"$(location :final.json)",
	],
	tool = ":gen_tool",
)`,
			wantGN: `compiled_action("gen_raw") {
	outputs = [
		"$target_gen_dir/raw.json",
	]
	args = [
		rebase_path("$target_gen_dir/raw.json", root_build_dir),
	]
	tool = ":gen_tool"
}
copy("copy_raw") {
	sources = [
		"$target_gen_dir/raw.json",
	]
	outputs = [
		"$target_gen_dir/copied.json",
	]
	deps = [
		":gen_raw",
	]
}
compiled_action("consume_copied") {
	sources = [
		"$target_gen_dir/copied.json",
	]
	outputs = [
		"$target_gen_dir/final.json",
	]
	args = [
		"--in",
		rebase_path("$target_gen_dir/copied.json", root_build_dir),
		"--out",
		rebase_path("$target_gen_dir/final.json", root_build_dir),
	]
	tool = ":gen_tool"
	deps = [
		":copy_raw",
	]
}`,
		},
		{
			name: "consumed by fx_cc_binary and fx_cc_library srcs and hdrs",
			bazel: `copy_file(
	name = "copy_config",
	src = "config.h.fuchsia",
	out = "config.h",
)

fx_cc_binary(
	name = "bin",
	srcs = [
		"main.cc",
		":copy_config",
	],
	deps = ["//sdk/lib/fit"],
)

fx_cc_library(
	name = "lib_private_hdr",
	srcs = [
		"lib.cc",
		":config.h",
	],
	implementation_deps = ["//sdk/lib/fit"],
)

fx_cc_library(
	name = "lib_public_hdr",
	srcs = ["lib.cc"],
	hdrs = [":copy_config"],
)`,
			wantGN: `copy("copy_config") {
	sources = [
		"config.h.fuchsia",
	]
	outputs = [
		"$target_gen_dir/config.h",
	]
}
executable("bin") {
	sources = [
		"main.cc",
		"$target_gen_dir/config.h",
	]
	deps = [
		"//sdk/lib/fit",
		":copy_config",
	]
}
static_library("lib_private_hdr") {
	sources = [
		"lib.cc",
		"$target_gen_dir/config.h",
	]
	deps = [
		"//sdk/lib/fit",
		":copy_config",
	]
}
static_library("lib_public_hdr") {
	sources = [
		"lib.cc",
	]
	public = [
		"$target_gen_dir/config.h",
	]
	public_deps = [
		":copy_config",
	]
}`,
		},
		{
			name: "consumed by fx_cc_shared_library srcs and hdrs",
			bazel: `copy_file(
	name = "copy_config",
	src = "config.h.fuchsia",
	out = "config.h",
)

fx_cc_shared_library(
	name = "shlib",
	srcs = [
		"shlib.cc",
		":copy_config",
	],
	hdrs = [":copy_config"],
	implementation_deps = ["//sdk/lib/fit"],
)`,
			wantGN: `copy("copy_config") {
	sources = [
		"config.h.fuchsia",
	]
	outputs = [
		"$target_gen_dir/config.h",
	]
}
shared_library("shlib") {
	sources = [
		"shlib.cc",
		"$target_gen_dir/config.h",
	]
	public = [
		"$target_gen_dir/config.h",
	]
	deps = [
		"//sdk/lib/fit",
		":copy_config",
	]
	public_deps = [
		":copy_config",
	]
}`,
		},
		{
			name: "same-name source file is not treated as self-reference",
			bazel: `copy_file(
	name = "futility_cmds.c",
	src = "futility_cmds.c",
	out = "gen/futility_cmds.c",
)`,
			wantGN: `copy("futility_cmds.c") {
	sources = [
		"futility_cmds.c",
	]
	outputs = [
		"$target_gen_dir/gen/futility_cmds.c",
	]
}`,
		},
		{
			name: "skipped copy_file is ignored",
			bazel: `# Bazel-only copy.
# @bazel2gn:skip
copy_file(
	name = "stage_exec",
	src = "run.sh",
	out = "staged_run.sh",
	is_executable = True,
)`,
			wantGN: ``,
		},
		{
			name: "conditional expression on src and raw_overwrite fallback on consumers",
			bazel: `copy_file(
	name = "copy_config",
	src = "linux.h" if is_linux else select({
		"@platforms//os:fuchsia": "fuchsia.h",
		"//conditions:default": "other.h",
	}),
	out = "config.h",
)

fx_cc_binary(
	name = "bin",
	srcs = [
		"main.cc",
		":copy_config",
	],
	deps = ["//sdk/lib/fit"],  # @bazel2gn:raw_overwrite:[ "//sdk/lib/custom" ]
)

fx_cc_library(
	name = "lib",
	srcs = [
		"lib.cc",
		":config.h",
	],
	implementation_deps = ["//sdk/lib/fit"],  # @bazel2gn:raw_overwrite:[ "//sdk/lib/custom_impl" ]
)`,
			wantGN: `copy("copy_config") {
	if (is_linux) {
		sources = [
			"linux.h",
		]
	} else {
		sources = []
		if (is_fuchsia) {
			sources += [
				"fuchsia.h",
			]
		} else {
			sources += [
				"other.h",
			]
		}
	}
	outputs = [
		"$target_gen_dir/config.h",
	]
}
executable("bin") {
	sources = [
		"main.cc",
		"$target_gen_dir/config.h",
	]
	deps = [ "//sdk/lib/custom" ]
	deps += [
		":copy_config",
	]
}
static_library("lib") {
	sources = [
		"lib.cc",
		"$target_gen_dir/config.h",
	]
	deps = [ "//sdk/lib/custom_impl" ]
	deps += [
		":copy_config",
	]
}`,
		},
		{
			name: "idk prebuilt srcs allowed",
			bazel: `copy_file(
	name = "copy_src",
	src = "in.cc",
	out = "out.cc",
)

idk_cc_static_library(
	name = "sdk_static",
	srcs = [":copy_src"],
	api_area = "Developer",
	category = "partner",
	idk_name = "sdk_static",
)`,
			wantGN: `copy("copy_src") {
	sources = [
		"in.cc",
	]
	outputs = [
		"$target_gen_dir/out.cc",
	]
}
sdk_static_library("sdk_static") {
	sources = [
		"$target_gen_dir/out.cc",
	]
	sdk_area = "Developer"
	category = "partner"
	sdk_name = "sdk_static"
	deps = [
		":copy_src",
	]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			lines, err := bazel2gn.FileToGN(f)
			if err != nil {
				t.Fatalf("FileToGN() failed: %v", err)
			}
			if diff := cmp.Diff(tc.wantGN, strings.Join(lines, "\n")); diff != "" {
				t.Errorf("FileToGN() diff (-want +got):\n%s", diff)
			}
		})
	}
}

func TestCopyFileToGNErrors(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			name: "missing src",
			bazel: `copy_file(
	name = "cfg",
	out = "cfg.h",
)`,
			wantErr: "missing `src` attribute in copy_file",
		},
		{
			name: "missing out",
			bazel: `copy_file(
	name = "cfg",
	src = "cfg.h.in",
)`,
			wantErr: "missing `out` attribute in copy_file",
		},
		{
			name: "out outside package",
			bazel: `copy_file(
	name = "cfg",
	src = "cfg.h.in",
	out = "../cfg.h",
)`,
			wantErr: "must be a path in the package",
		},
		{
			name: "out is parent dotdot",
			bazel: `copy_file(
	name = "cfg",
	src = "cfg.h.in",
	out = "..",
)`,
			wantErr: "must be a path in the package",
		},
		{
			name: "out is current dot",
			bazel: `copy_file(
	name = "cfg",
	src = "cfg.h.in",
	out = ".",
)`,
			wantErr: "must be a path in the package",
		},
		{
			name: "out is absolute path",
			bazel: `copy_file(
	name = "cfg",
	src = "cfg.h.in",
	out = "/tmp/cfg.h",
)`,
			wantErr: "must be a path in the package",
		},
		{
			name: "src is a list",
			bazel: `copy_file(
	name = "cfg",
	src = ["a.txt", "b.txt"],
	out = "cfg.txt",
)`,
			wantErr: "src must be a single file label, not a list",
		},
		{
			name: "is_executable True rejected",
			bazel: `copy_file(
	name = "script",
	src = "script.sh",
	out = "out.sh",
	is_executable = True,
)`,
			wantErr: "is_executable = True",
		},
		{
			name: "unsupported attribute",
			bazel: `copy_file(
	name = "cfg",
	src = "a.txt",
	out = "b.txt",
	deps = [":other"],
)`,
			wantErr: `attribute "deps" of copy_file`,
		},
		{
			name: "self-referencing copy_file",
			bazel: `copy_file(
	name = "self_copy",
	src = ":self_copy",
	out = "out.txt",
)`,
			wantErr: "cannot reference itself",
		},
		{
			name: "conditional inside select on src",
			bazel: `copy_file(
	name = "cfg",
	src = select({
		"@platforms//os:fuchsia": "a.h" if is_arm64 else "b.h",
	}),
	out = "cfg.h",
)`,
			wantErr: "conditional expressions inside select() are not supported",
		},
		{
			name: "idk_cc_source_library srcs referencing copy_file",
			bazel: `copy_file(
	name = "copy_src",
	src = "in.cc",
	out = "out.cc",
)

idk_cc_source_library(
	name = "sdk_src",
	srcs = [":copy_src"],
	api_area = "Developer",
	category = "partner",
	idk_name = "sdk_src",
)`,
			wantErr: `idk_cc_source_library cannot depend on copy_file target ":copy_src" in srcs`,
		},
		{
			name: "idk_cc_source_library hdrs referencing copy_file",
			bazel: `copy_file(
	name = "copy_hdr",
	src = "in.h",
	out = "out.h",
)

idk_cc_source_library(
	name = "sdk_src",
	hdrs = [":copy_hdr"],
	api_area = "Developer",
	category = "partner",
	idk_name = "sdk_src",
)`,
			wantErr: `idk_cc_source_library cannot depend on copy_file target ":copy_hdr" in hdrs`,
		},
		{
			name: "idk_cc_static_library hdrs referencing copy_file",
			bazel: `copy_file(
	name = "copy_hdr",
	src = "in.h",
	out = "out.h",
)

idk_cc_static_library(
	name = "sdk_static",
	hdrs = [":copy_hdr"],
	api_area = "Developer",
	category = "partner",
	idk_name = "sdk_static",
)`,
			wantErr: `idk_cc_static_library cannot depend on copy_file target ":copy_hdr" in hdrs`,
		},
		{
			name: "raw_overwrite on library deps with copy_file hdrs",
			bazel: `copy_file(
	name = "copy_hdr",
	src = "in.h",
	out = "out.h",
)

fx_cc_library(
	name = "lib",
	hdrs = [":copy_hdr"],
	deps = ["//sdk/lib/fit"],  # @bazel2gn:raw_overwrite:[ "//sdk/lib/custom" ]
)`,
			wantErr: "cannot inject copy_file dependencies into deps",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			_, err := bazel2gn.FileToGN(f)
			if err == nil {
				t.Fatalf("FileToGN() succeeded, want error containing %q", tc.wantErr)
			}
			if !strings.Contains(err.Error(), tc.wantErr) {
				t.Errorf("FileToGN() error = %q, want substring %q", err.Error(), tc.wantErr)
			}
		})
	}
}
