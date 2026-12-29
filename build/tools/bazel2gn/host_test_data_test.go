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

func TestRustcBinaryHostToolToGN(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "basic rustc_binary_host_tool without target_compatible_with",
			bazel: `rustc_binary_host_tool(
	name = "my_tool",
	srcs = ["src/main.rs"],
	edition = "2024",
	deps = ["//third_party/rust_crates/vendor:anyhow"],
)`,
			wantGN: `if (is_host) {
	rustc_binary("my_tool") {
		sources = [
			"src/main.rs",
		]
		edition = "2024"
		deps = [
			"//third_party/rust_crates:anyhow",
		]
	}
}`,
		},
		{
			name: "rustc_binary_host_tool deduplicates HOST_OS_CONSTRAINTS with binary_name and exclude_toolchain_tags",
			bazel: `rustc_binary_host_tool(
	name = "my_tool_bin",
	srcs = ["src/main.rs"],
	binary_name = "my_tool",
	edition = "2024",
	exclude_toolchain_tags = ["asan", "profile"],
	target_compatible_with = HOST_OS_CONSTRAINTS,
	visibility = ["//tools/foo:__pkg__"],
)`,
			wantGN: `if (is_host) {
	rustc_binary("my_tool_bin") {
		sources = [
			"src/main.rs",
		]
		output_name = "my_tool"
		edition = "2024"
		exclude_toolchain_tags = [
			"asan",
			"profile",
		]
		visibility = [
			":*",
			"//tools/foo:*",
		]
	}
}`,
		},
		{
			name: "host_rustc_test with crate pointing to rustc_binary_host_tool, test_data, and test_label",
			bazel: `rustc_binary_host_tool(
	name = "my_tool",
	srcs = [
		"src/main.rs",
		"src/util.rs",
	],
	edition = "2024",
	target_compatible_with = HOST_OS_CONSTRAINTS,
	deps = ["//third_party/rust_crates/vendor:anyhow"],
)

host_test_data_files(
	name = "fixtures",
	testonly = True,
	srcs = [
		"test_data/a.json",
		"test_data/sub/b.json",
	],
	dest_dir = "test_data/my_tool",
	preserve_package_relative_paths = True,
)

host_rustc_test(
	name = "my_tool_test",
	crate = ":my_tool",
	edition = "2024",
	test_data = [":fixtures"],
	test_label = "//tools/my_tool:my_tool_bin_test",
	deps = ["//third_party/rust_crates/vendor:tempfile"],
)`,
			wantGN: `if (is_host) {
	rustc_binary("my_tool") {
		sources = [
			"src/main.rs",
			"src/util.rs",
		]
		edition = "2024"
		deps = [
			"//third_party/rust_crates:anyhow",
		]
	}
}
if (is_host) {
	host_test_data("fixtures") {
		testonly = true
		sources = [
			"test_data/a.json",
			"test_data/sub/b.json",
		]
		outputs = [ "$root_out_dir/test_data/my_tool/{{source_target_relative}}" ]
	}
}
if (is_host) {
	rustc_test("my_tool_test") {
		sources = [
			"src/main.rs",
			"src/util.rs",
		]
		edition = "2024"
		deps = [
			"//third_party/rust_crates:anyhow",
		] + [
			"//third_party/rust_crates:tempfile",
		]
		source_root = "src/main.rs"
		data_deps = [
			":fixtures",
		]
	}
}`,
		},
		{
			name: "rustc_binary_host_tool with exec_properties and disable_instrumentation",
			bazel: `rustc_binary_host_tool(
	name = "heavy_tool",
	srcs = ["src/main.rs"],
	disable_instrumentation = True,
	edition = "2024",
	exec_properties = RBE_USE_LARGE_WORKER,
)`,
			wantGN: `if (is_host) {
	rustc_binary("heavy_tool") {
		sources = [
			"src/main.rs",
		]
		exclude_toolchain_tags = [ "instrumented" ]
		edition = "2024"
		_concurrent_jobs = concurrent_jobs.rust_highmem
		configs += _concurrent_jobs.configs
		forward_variables_from(_concurrent_jobs.vars, "*")
	}
}`,
		},
		{
			name: "host_go_test with test_data",
			bazel: `host_go_test(
	name = "foo_test",
	srcs = ["foo_test.go"],
	test_data = [
		":testdata",
		"//tools/shared:fixtures",
	],
)`,
			wantGN: `if (is_host) {
	go_test("foo_test") {
		sources = [
			"foo_test.go",
		]
		data_deps = [
			":testdata",
			"//tools/shared:fixtures",
		]
	}
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := bazel2gn.ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			gotLines, err := bazel2gn.FileToGNForPackage(f, "tools/my_tool")
			if err != nil {
				t.Fatalf("FileToGNForPackage failed: %v", err)
			}
			gotGN := strings.Join(gotLines, "\n")
			if diff := cmp.Diff(tc.wantGN, gotGN); diff != "" {
				t.Errorf("GN diff (-want +got):\n%s", diff)
			}
		})
	}
}

func TestHostTestDataFilesToGN(t *testing.T) {
	for _, tc := range []struct {
		name    string
		pkgPath string
		bazel   string
		wantGN  string
	}{
		{
			name:    "default mode flattens cross-package files by basename",
			pkgPath: "tools/my_tool",
			bazel: `host_test_data_files(
	name = "flat_data",
	srcs = [
		"sub/a.txt",
		"//src/sys/pkg/tests/pkg-resolver/template:keys/root.json",
	],
	dest_dir = "test_data/flat",
)`,
			wantGN: `if (is_host) {
	host_test_data("flat_data") {
		sources = [
			"sub/a.txt",
			"//src/sys/pkg/tests/pkg-resolver/template/keys/root.json",
		]
		outputs = [ "$root_out_dir/test_data/flat/{{source_file_part}}" ]
	}
}`,
		},
		{
			name:    "default mode without dest_dir flattens into root_out_dir",
			pkgPath: "tools/my_tool",
			bazel: `host_test_data_files(
	name = "top_flat",
	srcs = ["sub/a.txt"],
)`,
			wantGN: `if (is_host) {
	host_test_data("top_flat") {
		sources = [
			"sub/a.txt",
		]
		outputs = [ "$root_out_dir/{{source_file_part}}" ]
	}
}`,
		},
		{
			name:    "preserve_package_relative_paths without dest_dir",
			pkgPath: "tools/my_tool",
			bazel: `host_test_data_files(
	name = "data",
	srcs = [
		"a.txt",
		"sub/nested/b.txt",
	],
	preserve_package_relative_paths = True,
)`,
			wantGN: `if (is_host) {
	host_test_data("data") {
		sources = [
			"a.txt",
			"sub/nested/b.txt",
		]
		outputs = [ "$root_out_dir/{{source_target_relative}}" ]
	}
}`,
		},
		{
			name:    "preserve_package_relative_paths with dest_dir, deps, visibility, and HOST_OS_CONSTRAINTS",
			pkgPath: "tools/my_tool",
			bazel: `host_test_data_files(
	name = "data",
	testonly = True,
	srcs = [
		"fixtures/a.txt",
		"fixtures/nested/b.txt",
	],
	dest_dir = "test_data/my_tool/",
	preserve_package_relative_paths = True,
	target_compatible_with = HOST_OS_CONSTRAINTS,
	visibility = ["//tools/other:__pkg__"],
	deps = [":shared_data"],
)`,
			wantGN: `if (is_host) {
	host_test_data("data") {
		testonly = true
		sources = [
			"fixtures/a.txt",
			"fixtures/nested/b.txt",
		]
		outputs = [ "$root_out_dir/test_data/my_tool/{{source_target_relative}}" ]
		visibility = [
			":*",
			"//tools/other:*",
		]
		deps = [
			":shared_data",
		]
	}
}`,
		},
		{
			name:    "preserve_repo_relative_paths with cross-package sources",
			pkgPath: "tools/my_tool",
			bazel: `host_test_data_files(
	name = "repo_data",
	srcs = [
		"a.txt",
		"//build/bazel/scripts:runfiles_utils.py",
	],
	dest_dir = "repo_rel",
	preserve_repo_relative_paths = True,
)`,
			wantGN: `if (is_host) {
	host_test_data("repo_data") {
		sources = [
			"a.txt",
			"//build/bazel/scripts/runfiles_utils.py",
		]
		outputs = [ "$root_out_dir/repo_rel/{{source_root_relative_dir}}/{{source_file_part}}" ]
	}
}`,
		},
		{
			name:    "strip_prefix single destination directory emits single host_test_data",
			pkgPath: "tools/my_tool",
			bazel: `host_test_data_files(
	name = "stripped_flat",
	testonly = True,
	srcs = [
		"fixtures/a.txt",
		"fixtures/b.txt",
	],
	dest_dir = "test_data/my_tool",
	strip_prefix = "fixtures/",
)`,
			wantGN: `if (is_host) {
	host_test_data("stripped_flat") {
		testonly = true
		sources = [
			"fixtures/a.txt",
			"fixtures/b.txt",
		]
		outputs = [ "$root_out_dir/test_data/my_tool/{{source_file_part}}" ]
	}
}`,
		},
		{
			name:    "strip_prefix multiple destination directories emits private subtargets and group",
			pkgPath: "tools/my_tool",
			bazel: `host_test_data_files(
	name = "stripped_tree",
	testonly = True,
	srcs = [
		"fixtures/root.txt",
		"fixtures/sub/a.txt",
		"fixtures/sub/b.txt",
		"fixtures/sub/deep/c.txt",
	],
	dest_dir = "test_data/my_tool",
	strip_prefix = "fixtures",
	visibility = ["//tools/other:__pkg__"],
	deps = [":extra_data"],
)`,
			wantGN: `if (is_host) {
	host_test_data("stripped_tree.0") {
		visibility = [
			":stripped_tree",
			":stripped_tree.0",
		]
		sources = [ "fixtures/root.txt" ]
		outputs = [ "$root_out_dir/test_data/my_tool/{{source_file_part}}" ]
	}
	host_test_data("stripped_tree.1") {
		visibility = [
			":stripped_tree",
			":stripped_tree.1",
		]
		sources = [
			"fixtures/sub/a.txt",
			"fixtures/sub/b.txt",
		]
		outputs = [ "$root_out_dir/test_data/my_tool/sub/{{source_file_part}}" ]
	}
	host_test_data("stripped_tree.2") {
		visibility = [
			":stripped_tree",
			":stripped_tree.2",
		]
		sources = [ "fixtures/sub/deep/c.txt" ]
		outputs = [ "$root_out_dir/test_data/my_tool/sub/deep/{{source_file_part}}" ]
	}
	group("stripped_tree") {
		testonly = true
		visibility = [
			":*",
			"//tools/other:*",
		]
		public_deps = [
			":stripped_tree.0",
			":stripped_tree.1",
			":stripped_tree.2",
		]
		deps = [
			":extra_data",
		]
	}
}`,
		},
		{
			name:    "strip_prefix with testonly = False propagates testonly = false",
			pkgPath: "tools/my_tool",
			bazel: `host_test_data_files(
	name = "sdk_data",
	testonly = False,
	srcs = [
		"fixtures/a.txt",
		"fixtures/sub/b.txt",
	],
	strip_prefix = "fixtures",
)`,
			wantGN: `if (is_host) {
	host_test_data("sdk_data.0") {
		testonly = false
		visibility = [
			":sdk_data",
			":sdk_data.0",
		]
		sources = [ "fixtures/a.txt" ]
		outputs = [ "$root_out_dir/{{source_file_part}}" ]
	}
	host_test_data("sdk_data.1") {
		testonly = false
		visibility = [
			":sdk_data",
			":sdk_data.1",
		]
		sources = [ "fixtures/sub/b.txt" ]
		outputs = [ "$root_out_dir/sub/{{source_file_part}}" ]
	}
	group("sdk_data") {
		testonly = false
		public_deps = [
			":sdk_data.0",
			":sdk_data.1",
		]
	}
}`,
		},
		{
			name:    "preserve_package_relative_paths consuming same-file write_file and copy_file across directories",
			pkgPath: "tools/my_tool",
			bazel: `write_file(
	name = "gen_cfg",
	out = "sub/config.json",
	content = ["{}"],
)

copy_file(
	name = "copied_txt",
	src = "orig.txt",
	out = "top.txt",
)

host_test_data_files(
	name = "mixed_data",
	srcs = [
		":gen_cfg",
		":copied_txt",
		"sub/static.txt",
	],
	dest_dir = "test_data",
	preserve_package_relative_paths = True,
	deps = [":other_data"],
)`,
			wantGN: `generated_file("gen_cfg") {
	outputs = [ "$target_gen_dir/sub/config.json" ]
	contents = "{}"
}
copy("copied_txt") {
	sources = [
		"orig.txt",
	]
	outputs = [
		"$target_gen_dir/top.txt",
	]
}
if (is_host) {
	host_test_data("mixed_data.0") {
		visibility = [
			":mixed_data",
			":mixed_data.0",
		]
		sources = [
			"$target_gen_dir/sub/config.json",
			"sub/static.txt",
		]
		outputs = [ "$root_out_dir/test_data/sub/{{source_file_part}}" ]
		deps = [ ":gen_cfg" ]
	}
	host_test_data("mixed_data.1") {
		visibility = [
			":mixed_data",
			":mixed_data.1",
		]
		sources = [ "$target_gen_dir/top.txt" ]
		outputs = [ "$root_out_dir/test_data/{{source_file_part}}" ]
		deps = [ ":copied_txt" ]
	}
	group("mixed_data") {
		testonly = true
		public_deps = [
			":mixed_data.0",
			":mixed_data.1",
		]
		deps = [
			":other_data",
		]
	}
}`,
		},
		{
			name:    "default basename flattening consuming same-file write_file merges deps",
			pkgPath: "tools/my_tool",
			bazel: `write_file(
	name = "gen_cfg",
	out = "sub/config.json",
	content = ["{}"],
)

host_test_data_files(
	name = "flat_gen",
	srcs = [
		":gen_cfg",
		"static.txt",
	],
	dest_dir = "test_data",
	deps = [":other_data"],
)`,
			wantGN: `generated_file("gen_cfg") {
	outputs = [ "$target_gen_dir/sub/config.json" ]
	contents = "{}"
}
if (is_host) {
	host_test_data("flat_gen") {
		sources = [
			"$target_gen_dir/sub/config.json",
			"static.txt",
		]
		outputs = [ "$root_out_dir/test_data/{{source_file_part}}" ]
		deps = [
			":other_data",
			":gen_cfg",
		]
	}
}`,
		},
		{
			name:    "preserve_repo_relative_paths with same-file write_file",
			pkgPath: "tools/my_tool",
			bazel: `write_file(
	name = "gen_cfg",
	out = "config.json",
	content = ["{}"],
)

host_test_data_files(
	name = "repo_gen",
	srcs = [
		":gen_cfg",
		"//other/pkg:file.txt",
	],
	dest_dir = "repo",
	preserve_repo_relative_paths = True,
)`,
			wantGN: `generated_file("gen_cfg") {
	outputs = [ "$target_gen_dir/config.json" ]
	contents = "{}"
}
if (is_host) {
	host_test_data("repo_gen.0") {
		visibility = [
			":repo_gen",
			":repo_gen.0",
		]
		sources = [ "$target_gen_dir/config.json" ]
		outputs = [ "$root_out_dir/repo/tools/my_tool/{{source_file_part}}" ]
		deps = [ ":gen_cfg" ]
	}
	host_test_data("repo_gen.1") {
		visibility = [
			":repo_gen",
			":repo_gen.1",
		]
		sources = [ "//other/pkg/file.txt" ]
		outputs = [ "$root_out_dir/repo/other/pkg/{{source_file_part}}" ]
	}
	group("repo_gen") {
		testonly = true
		public_deps = [
			":repo_gen.0",
			":repo_gen.1",
		]
	}
}`,
		},
		{
			name:    "preserve_package_relative_paths with select in srcs and assert_no_deps tag",
			pkgPath: "tools/my_tool",
			bazel: `host_test_data_files(
	name = "cond_data",
	srcs = select({
		"@platforms//cpu:x86_64": ["x64/a.bin"],
		"//conditions:default": ["arm64/a.bin"],
	}),
	dest_dir = "test_data",
	preserve_package_relative_paths = True,
	tags = [
		"manual",
		"assert_no_deps=//tools/forbidden:dep",
	],
)`,
			wantGN: `if (is_host) {
	host_test_data("cond_data") {
		if (current_cpu == "x64") {
			sources = [
				"x64/a.bin",
			]
		} else {
			sources = [
				"arm64/a.bin",
			]
		}
		outputs = [ "$root_out_dir/test_data/{{source_target_relative}}" ]
		assert_no_deps = [
			"//tools/forbidden:dep",
		]
	}
}`,
		},
		{
			name:    "default mode with select in deps and same-file gzip",
			pkgPath: "tools/my_tool",
			bazel: `gzip(
	name = "compressed",
	src = "raw.bin",
	output = "raw.bin.gz",
)

host_test_data_files(
	name = "gz_data",
	srcs = [":compressed"],
	dest_dir = "test_data",
	deps = select({
		"@platforms//cpu:x86_64": [":x64_extra"],
		"//conditions:default": [":other_extra"],
	}),
)`,
			wantGN: `gzip("compressed") {
	input = "raw.bin"
	output = "$target_gen_dir/raw.bin.gz"
}
if (is_host) {
	host_test_data("gz_data") {
		sources = [
			"$target_gen_dir/raw.bin.gz",
		]
		outputs = [ "$root_out_dir/test_data/{{source_file_part}}" ]
		if (current_cpu == "x64") {
			deps = [
				":x64_extra",
			]
		} else {
			deps = [
				":other_extra",
			]
		}
		deps += [
			":compressed",
		]
	}
}`,
		},
		{
			name:    "raw_overwrite on deps list preserves generated deps via +=",
			pkgPath: "tools/my_tool",
			bazel: `write_file(
	name = "gen_cfg",
	out = "config.json",
	content = ["{}"],
)

host_test_data_files(
	name = "raw_deps_data",
	srcs = [":gen_cfg"],
	dest_dir = "test_data",
	deps = [":ignored"],  # @bazel2gn:raw_overwrite:[ ":custom_dep" ]
)`,
			wantGN: `generated_file("gen_cfg") {
	outputs = [ "$target_gen_dir/config.json" ]
	contents = "{}"
}
if (is_host) {
	host_test_data("raw_deps_data") {
		sources = [
			"$target_gen_dir/config.json",
		]
		outputs = [ "$root_out_dir/test_data/{{source_file_part}}" ]
		deps = [ ":custom_dep" ]
		deps += [
			":gen_cfg",
		]
	}
}`,
		},
		{
			name:    "skipped dep matching generated source still appends generated dep",
			pkgPath: "tools/my_tool",
			bazel: `write_file(
	name = "gen_cfg",
	out = "config.json",
	content = ["{}"],
)

host_test_data_files(
	name = "skip_dep_data",
	srcs = [":gen_cfg"],
	dest_dir = "test_data",
	deps = [
		":other_dep",
		# @bazel2gn:skip
		":gen_cfg",
	],
)`,
			wantGN: `generated_file("gen_cfg") {
	outputs = [ "$target_gen_dir/config.json" ]
	contents = "{}"
}
if (is_host) {
	host_test_data("skip_dep_data") {
		sources = [
			"$target_gen_dir/config.json",
		]
		outputs = [ "$root_out_dir/test_data/{{source_file_part}}" ]
		deps = [
			":other_dep",
			":gen_cfg",
		]
	}
}`,
		},
		{
			name:    "deduplicates identical (destPath, gnSrc) mappings in srcs",
			pkgPath: "tools/my_tool",
			bazel: `host_test_data_files(
	name = "dedup_data",
	srcs = [
		"fixtures/a.txt",
		":fixtures/a.txt",
		"fixtures/sub/b.txt",
		"fixtures/sub/b.txt",
	],
	dest_dir = "test_data",
	strip_prefix = "fixtures",
)`,
			wantGN: `if (is_host) {
	host_test_data("dedup_data.0") {
		visibility = [
			":dedup_data",
			":dedup_data.0",
		]
		sources = [ "fixtures/a.txt" ]
		outputs = [ "$root_out_dir/test_data/{{source_file_part}}" ]
	}
	host_test_data("dedup_data.1") {
		visibility = [
			":dedup_data",
			":dedup_data.1",
		]
		sources = [ "fixtures/sub/b.txt" ]
		outputs = [ "$root_out_dir/test_data/sub/{{source_file_part}}" ]
	}
	group("dedup_data") {
		testonly = true
		public_deps = [
			":dedup_data.0",
			":dedup_data.1",
		]
	}
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := bazel2gn.ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			gotLines, err := bazel2gn.FileToGNForPackage(f, tc.pkgPath)
			if err != nil {
				t.Fatalf("FileToGNForPackage failed: %v", err)
			}
			gotGN := strings.Join(gotLines, "\n")
			if diff := cmp.Diff(tc.wantGN, gotGN); diff != "" {
				t.Errorf("GN diff (-want +got):\n%s", diff)
			}
		})
	}
}

func TestHostTestDataMapToGN(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "single renamed entry emits single host_test_data",
			bazel: `host_test_data_map(
	name = "single_map",
	testonly = True,
	files_map = {
		"test_data/renamed.txt": "src/original.txt",
	},
	target_compatible_with = HOST_OS_CONSTRAINTS,
)`,
			wantGN: `if (is_host) {
	host_test_data("single_map") {
		testonly = true
		sources = [ "src/original.txt" ]
		outputs = [ "$root_out_dir/test_data/renamed.txt" ]
	}
}`,
		},
		{
			name: "multiple unrenamed entries in same directory emit single host_test_data",
			bazel: `host_test_data_map(
	name = "same_dir_map",
	files_map = {
		"test_data/a.txt": "fixtures/a.txt",
		"test_data/b.txt": "//other/pkg:b.txt",
	},
)`,
			wantGN: `if (is_host) {
	host_test_data("same_dir_map") {
		sources = [
			"fixtures/a.txt",
			"//other/pkg/b.txt",
		]
		outputs = [ "$root_out_dir/test_data/{{source_file_part}}" ]
	}
}`,
		},
		{
			name: "mixed directories, renames, and same-file write_file emit subtargets and group",
			bazel: `write_file(
	name = "gen_file",
	out = "gen.json",
	content = ["{}"],
)

host_test_data_map(
	name = "complex_map",
	testonly = True,
	files_map = {
		"data/a.txt": "src/a.txt",
		"data/b.txt": "src/b.txt",
		"data/custom.json": ":gen_file",
		"other/c.txt": "src/c.txt",
	},
	visibility = ["//tools/foo:__pkg__"],
)`,
			wantGN: `generated_file("gen_file") {
	outputs = [ "$target_gen_dir/gen.json" ]
	contents = "{}"
}
if (is_host) {
	host_test_data("complex_map.0") {
		visibility = [
			":complex_map",
			":complex_map.0",
		]
		sources = [
			"src/a.txt",
			"src/b.txt",
		]
		outputs = [ "$root_out_dir/data/{{source_file_part}}" ]
	}
	host_test_data("complex_map.1") {
		visibility = [
			":complex_map",
			":complex_map.1",
		]
		sources = [ "$target_gen_dir/gen.json" ]
		outputs = [ "$root_out_dir/data/custom.json" ]
		deps = [ ":gen_file" ]
	}
	host_test_data("complex_map.2") {
		visibility = [
			":complex_map",
			":complex_map.2",
		]
		sources = [ "src/c.txt" ]
		outputs = [ "$root_out_dir/other/c.txt" ]
	}
	group("complex_map") {
		testonly = true
		visibility = [
			":*",
			"//tools/foo:*",
		]
		public_deps = [
			":complex_map.0",
			":complex_map.1",
			":complex_map.2",
		]
	}
}`,
		},
		{
			name: "path_overwrite on files_map entry without trailing comma",
			bazel: `rustc_binary_host_tool(
	name = "my_tool",
	srcs = ["src/main.rs"],
	edition = "2024",
)

write_file(
	name = "gen_cfg",
	out = "config.json",
	content = ["{}"],
)

host_test_data_map(
	name = "overwrite_map",
	files_map = {
		"tools/my_tool": ":my_tool",  # @bazel2gn:path_overwrite:$root_out_dir/my_tool
		"cfg/config.json": ":gen_cfg"  # @bazel2gn:path_overwrite:$target_gen_dir/custom.json
	},
)`,
			wantGN: `if (is_host) {
	rustc_binary("my_tool") {
		sources = [
			"src/main.rs",
		]
		edition = "2024"
	}
}
generated_file("gen_cfg") {
	outputs = [ "$target_gen_dir/config.json" ]
	contents = "{}"
}
if (is_host) {
	host_test_data("overwrite_map.0") {
		visibility = [
			":overwrite_map",
			":overwrite_map.0",
		]
		sources = [ "$root_out_dir/my_tool" ]
		outputs = [ "$root_out_dir/tools/my_tool" ]
	}
	host_test_data("overwrite_map.1") {
		visibility = [
			":overwrite_map",
			":overwrite_map.1",
		]
		sources = [ "$target_gen_dir/custom.json" ]
		outputs = [ "$root_out_dir/cfg/config.json" ]
	}
	group("overwrite_map") {
		testonly = true
		public_deps = [
			":overwrite_map.0",
			":overwrite_map.1",
		]
	}
}`,
		},
		{
			name: "copy_file output outside $target_gen_dir in host_test_data_map",
			bazel: `copy_file(
	name = "copied",
	src = "in.bin",
	out = "out.bin",  # @bazel2gn:path_overwrite:$root_out_dir/out.bin
)

host_test_data_map(
	name = "copied_map",
	files_map = {
		"data/out.bin": ":copied",
	},
)`,
			wantGN: `copy("copied") {
	sources = [
		"in.bin",
	]
	outputs = [
		"$root_out_dir/out.bin",
	]
}
if (is_host) {
	host_test_data("copied_map") {
		sources = [ "$root_out_dir/out.bin" ]
		outputs = [ "$root_out_dir/data/out.bin" ]
		deps = [
			":copied",
		]
	}
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := bazel2gn.ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			gotLines, err := bazel2gn.FileToGNForPackage(f, "tools/my_tool")
			if err != nil {
				t.Fatalf("FileToGNForPackage failed: %v", err)
			}
			gotGN := strings.Join(gotLines, "\n")
			if diff := cmp.Diff(tc.wantGN, gotGN); diff != "" {
				t.Errorf("GN diff (-want +got):\n%s", diff)
			}
		})
	}
}

func TestHostTestDataErrors(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			name: "missing srcs",
			bazel: `host_test_data_files(
	name = "data",
)`,
			wantErr: "missing `srcs` attribute in host_test_data_files",
		},
		{
			name: "empty srcs",
			bazel: `host_test_data_files(
	name = "data",
	srcs = [],
)`,
			wantErr: "requires at least one file in `srcs`",
		},
		{
			name: "conflicting preserve_package_relative_paths and strip_prefix",
			bazel: `host_test_data_files(
	name = "data",
	srcs = ["a/b.txt"],
	preserve_package_relative_paths = True,
	strip_prefix = "a",
)`,
			wantErr: "cannot set both `preserve_package_relative_paths = True` and `strip_prefix`",
		},
		{
			name: "conflicting preserve_package_relative_paths and preserve_repo_relative_paths",
			bazel: `host_test_data_files(
	name = "data",
	srcs = ["a/b.txt"],
	preserve_package_relative_paths = True,
	preserve_repo_relative_paths = True,
)`,
			wantErr: "cannot set both `preserve_package_relative_paths = True` and `preserve_repo_relative_paths = True`",
		},
		{
			name: "conflicting preserve_repo_relative_paths and strip_prefix",
			bazel: `host_test_data_files(
	name = "data",
	srcs = ["a/b.txt"],
	preserve_repo_relative_paths = True,
	strip_prefix = "a",
)`,
			wantErr: "cannot set both `preserve_repo_relative_paths = True` and `strip_prefix`",
		},
		{
			name: "leading slash in dest_dir",
			bazel: `host_test_data_files(
	name = "data",
	srcs = ["a.txt"],
	dest_dir = "/abs/dir",
)`,
			wantErr: "dest_dir must be a relative path",
		},
		{
			name: "parent traversal in strip_prefix",
			bazel: `host_test_data_files(
	name = "data",
	srcs = ["a.txt"],
	strip_prefix = "../escape",
)`,
			wantErr: "strip_prefix contains invalid path segment",
		},
		{
			name: "strip_prefix mismatch",
			bazel: `host_test_data_files(
	name = "data",
	srcs = ["other/a.txt"],
	strip_prefix = "fixtures",
)`,
			wantErr: `does not start with strip_prefix "fixtures"`,
		},
		{
			name: "cross-package source in preserve_package_relative_paths mode",
			bazel: `host_test_data_files(
	name = "data",
	srcs = ["//other/pkg:a.txt"],
	preserve_package_relative_paths = True,
)`,
			wantErr: "is outside package",
		},
		{
			name: "same-file binary target in host_test_data_files srcs",
			bazel: `rustc_binary_host_tool(
	name = "my_tool",
	srcs = ["src/main.rs"],
	edition = "2024",
)

host_test_data_files(
	name = "tool_data",
	srcs = [":my_tool"],
)`,
			wantErr: `names the rustc_binary_host_tool() target "my_tool" of the same file`,
		},
		{
			name: "same-file binary target in host_test_data_map files_map",
			bazel: `rustc_binary_host_tool(
	name = "my_tool",
	srcs = ["src/main.rs"],
	edition = "2024",
)

host_test_data_map(
	name = "tool_data",
	files_map = {"my_tool": ":my_tool"},
)`,
			wantErr: `names the rustc_binary_host_tool() target "my_tool" of the same file`,
		},
		{
			name: "unknown attribute on host_test_data_files",
			bazel: `host_test_data_files(
	name = "data",
	srcs = ["a.txt"],
	unknown_attr = True,
)`,
			wantErr: `bazel2gn doesn't support attribute "unknown_attr" of host_test_data_files`,
		},
		{
			name: "empty files_map on host_test_data_map",
			bazel: `host_test_data_map(
	name = "empty_map",
	files_map = {},
)`,
			wantErr: "requires at least one entry in `files_map`",
		},
		{
			name: "parent traversal in host_test_data_map destination",
			bazel: `host_test_data_map(
	name = "bad_map",
	files_map = {"../escape.txt": "a.txt"},
)`,
			wantErr: "files_map destination path contains invalid path segment",
		},
		{
			name: "duplicate destination in host_test_data_map",
			bazel: `host_test_data_map(
	name = "dup_map",
	files_map = {
		"a.txt": "x.txt",
		"a.txt": "y.txt",
	},
)`,
			wantErr: `duplicate destination path "a.txt"`,
		},
		{
			name: "non-dict files_map in host_test_data_map",
			bazel: `host_test_data_map(
	name = "var_map",
	files_map = MY_MAP,
)`,
			wantErr: "files_map must be a dictionary literal",
		},
		{
			name: "raw_attribute rejected on host_test_data_files",
			bazel: `# @bazel2gn:raw_attribute:foo = "bar"
host_test_data_files(
	name = "data",
	srcs = ["a.txt"],
)`,
			wantErr: "raw_attribute annotation is not supported on host_test_data_files",
		},
		{
			name: "path_overwrite outside $target_gen_dir rejected in preserve_package_relative_paths mode",
			bazel: `host_test_data_files(
	name = "data",
	srcs = [
		"a.txt",  # @bazel2gn:path_overwrite:$root_out_dir/a.txt
	],
	dest_dir = "test_data",
	preserve_package_relative_paths = True,
)`,
			wantErr: `does not support generated output "$root_out_dir/a.txt" outside $target_gen_dir in this mode`,
		},
		{
			name: "copy_file output outside $target_gen_dir rejected in preserve_package_relative_paths mode",
			bazel: `copy_file(
	name = "copied",
	src = "in.bin",
	out = "out.bin",  # @bazel2gn:path_overwrite:$root_out_dir/out.bin
)

host_test_data_files(
	name = "data",
	srcs = [":copied"],
	dest_dir = "test_data",
	preserve_package_relative_paths = True,
)`,
			wantErr: `does not support generated output "$root_out_dir/out.bin" outside $target_gen_dir in this mode`,
		},
		{
			name: "raw_overwrite on srcs rejected with strip_prefix",
			bazel: `host_test_data_files(
	name = "data",
	srcs = ["fixtures/a.txt"],  # @bazel2gn:raw_overwrite:[ "fixtures/a.txt" ]
	strip_prefix = "fixtures",
)`,
			wantErr: `does not support raw_overwrite on srcs with strip_prefix`,
		},
		{
			name: "raw_overwrite on files_map rejected",
			bazel: `host_test_data_map(
	name = "data",
	files_map = {"a.txt": "a.txt"},  # @bazel2gn:raw_overwrite:{ "a.txt": "a.txt" }
)`,
			wantErr: `does not support raw_overwrite on files_map`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := bazel2gn.ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			_, err = bazel2gn.FileToGNForPackage(f, "tools/my_tool")
			if err == nil {
				t.Fatalf("expected error containing %q, got nil", tc.wantErr)
			}
			if !strings.Contains(err.Error(), tc.wantErr) {
				t.Errorf("got error %q, want substring %q", err.Error(), tc.wantErr)
			}
		})
	}
}
