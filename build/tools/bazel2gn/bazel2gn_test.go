// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn_test

import (
	"fmt"
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
	"go.fuchsia.dev/fuchsia/build/tools/bazel2gn"
	"go.starlark.net/syntax"
)

// toSyntaxFile is a test helper that parses the input string (content of a
// BUILD.bazel file) to a *syntax.File.
func toSyntaxFile(t *testing.T, s string) *syntax.File {
	t.Helper()

	f, err := bazel2gn.ParseBytes("BUILD.bazel.test", []byte(s))
	if err != nil {
		t.Fatalf("Failed to parse test Bazel build file: %v, file content:\n%s", err, s)
	}
	return f
}

// bazelToGN is a test helper that converts all statements in a *syntax.File to
// content of a BUILD.gn.
func bazelToGN(f *syntax.File) (string, error) {
	var gotLines []string
	for _, stmt := range f.Stmts {
		lines, err := bazel2gn.StmtToGN(stmt)
		if err != nil {
			return "", fmt.Errorf("converting Bazel statement to GN: %v", err)
		}
		gotLines = append(gotLines, lines...)
	}
	return strings.Join(gotLines, "\n"), nil
}

func TestStmtToGN(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "metrics_registry",
			bazel: `load("//third_party/cobalt:metrics_registry.bzl", "metrics_registry")

metrics_registry(
	name = "scheduling_metrics_registry",
	generate_binarypb = False,
	generate_cc = True,
	global_registry = True,
	namespace = "cobalt_registry",
	project_id = 13,
)`,
			wantGN: `metrics_registry("scheduling_metrics_registry") {
	generate_binarypb = false
	generate_cc = true
	global = true
	namespace = "cobalt_registry"
	project_id = 13
}`,
		},
		{
			name: "Vulkan C++ wrapper templates",
			bazel: `vulkan_executable(
	name = "escher_rainfall",
	srcs = ["rainfall_demo.cc"],
	deps = ["//src/ui/examples/escher/common"],
)

vulkan_test(
	name = "escher_unittests",
	testonly = True,
	srcs = ["run_all_unittests.cc"],
	deps = ["//src/ui/lib/escher/test/common:gtest_escher"],
)`,
			wantGN: `vulkan_executable("escher_rainfall") {
	sources = [
		"rainfall_demo.cc",
	]
	deps = [
		"//src/ui/examples/escher/common",
	]
}
vulkan_test("escher_unittests") {
	sources = [
		"run_all_unittests.cc",
	]
	deps = [
		"//src/ui/lib/escher/test/common:gtest_escher",
	]
}`,
		},
		{
			name: "Simple Go targets",
			bazel: `load("@io_bazel_rules_go//go:def.bzl", "go_binary", "go_library", "go_test")

go_library(
	name = "bazel2gn",
	srcs = [
		"bazel2gn.go",
	],
	deps = [
		"//third_party/golibs:go.starlark.net/syntax",
	],
)

go_binary(
	name = "cmd",
	srcs = [
		"cmd/main.go",
	],
	deps = [
		":bazel2gn",
		"//third_party/golibs:go.starlark.net/starlark",
		"//third_party/golibs:go.starlark.net/syntax",
	],
)

go_test(
	name = "bazel2gn_tests",
	size = "small",
	embed = [ ":bazel2gn" ],
	srcs = [
		"bazel2gn_test.go",
	],
	deps = [
		"//third_party/golibs:github.com/google/go-cmp/cmp",
		"//third_party/golibs:go.starlark.net/starlark",
		"//third_party/golibs:go.starlark.net/syntax",
	],
)`,
			wantGN: `go_library("bazel2gn") {
	sources = [
		"bazel2gn.go",
	]
	deps = [
		"//third_party/golibs:go.starlark.net/syntax",
	]
}
go_binary("cmd") {
	sources = [
		"cmd/main.go",
	]
	deps = [
		":bazel2gn",
		"//third_party/golibs:go.starlark.net/starlark",
		"//third_party/golibs:go.starlark.net/syntax",
	]
}
go_test("bazel2gn_tests") {
	embed = [
		":bazel2gn",
	]
	sources = [
		"bazel2gn_test.go",
	]
	deps = [
		"//third_party/golibs:github.com/google/go-cmp/cmp",
		"//third_party/golibs:go.starlark.net/starlark",
		"//third_party/golibs:go.starlark.net/syntax",
	]
}`,
		},
		{
			name: "Test suite",
			bazel: `test_suite(
	name = "tests",
	tags = ["manual"],
	target_compatible_with = ["@platforms//os:fuchsia"],
	tests = [
		"//tools/check-licenses/directory:directory_test",
		"//tools/check-licenses/file:file_test",
	],
	visibility = ["//tools:__pkg__"],
)`,
			wantGN: "",
		},
		{
			name: "Stamp group",
			bazel: `stamp_group(
	name = "tests",
	deps = [
		"//tools/check-licenses/directory:directory_test",
		"//tools/check-licenses/file:file_test",
	],
)`,
			wantGN: `group("tests") {
	deps = [
		"//tools/check-licenses/directory:directory_test",
		"//tools/check-licenses/file:file_test",
	]
}`,
		},
		{
			name: "Simple Python targets",
			bazel: `load("@rules_python//python:defs.bzl", "py_binary", "py_library")
load("//build/bazel/rules/python:python_c_extension.bzl", "python_c_extension")

py_library(
	name = "generate_version_history",
	srcs = ["__init__.py"],
	imports = [".."],
)

py_binary(
	name = "generate_version_history_bin",
	srcs = ["cmd.py"],
	main = "cmd.py",
	deps = [":generate_version_history"],
)

python_c_extension(
	name = "my_ext",
	srcs = ["mod.cc", "mod.h"],
	defines = ["Py_LIMITED_API=0x030b00f0"],
	stubs_root = "my_ext",
	stubs = ["__init__.pyi"],
	visibility = ["//visibility:public"],
	deps = [":abi"],
)`,
			wantGN: `python_library("generate_version_history") {
	sources = [
		"__init__.py",
	]
	imports = [
		"..",
	]
	enable_mypy = false
}
python_binary("generate_version_history_bin") {
	sources = [
		"cmd.py",
	]
	main_source = "cmd.py"
	deps = [
		":generate_version_history",
	]
	enable_mypy = false
}
if (is_host && is_linux) {
	python_c_extension("my_ext") {
		sources = [
			"mod.cc",
			"mod.h",
		]
		defines = [
			"Py_LIMITED_API=0x030b00f0",
		]
		stubs_root = "my_ext"
		stubs = [
			"__init__.pyi",
		]
		visibility = [
			"*",
		]
		deps = [
			":abi",
		]
	}
}`,
		},
		{
			name: "Python zipapp binary and py_data_package are Bazel-only",
			bazel: `load("@rules_python//python:defs.bzl", "py_library")
load("//build/bazel/rules/python:py_data_package.bzl", "py_data_package")
load("//build/bazel/rules/python:py_zipapp_binary.bzl", "py_zipapp_binary")

py_data_package(
	name = "data",
	srcs = ["data.txt"],
)

# @bazel2gn:raw_attribute:data_package_name = "data"
# @bazel2gn:raw_attribute:data_sources = [ "data.txt" ]
py_library(
	name = "lib",
	srcs = ["lib.py"],
	deps = [":data"],  # @bazel2gn:skip
)

py_zipapp_binary(
	name = "tool",
	main = "tool.py",
	deps = [":lib"],
)`,
			wantGN: `python_library("lib") {
	sources = [
		"lib.py",
	]
	enable_mypy = false
	data_package_name = "data"
	data_sources = [ "data.txt" ]
}`,
		},
		{
			name: "py_library with imports",
			bazel: `py_library(
	name = "current_dir",
	srcs = ["current_dir.py"],
	imports = ["."],
)

py_library(
	name = "vendored",
	srcs = [
		"src/foo/__init__.py",
		"src/foo/bar.py",
	],
	imports = ["src"],
)`,
			wantGN: `python_library("current_dir") {
	sources = [
		"current_dir.py",
	]
	imports = [
		".",
	]
	enable_mypy = false
}
python_library("vendored") {
	sources = [
		"src/foo/__init__.py",
		"src/foo/bar.py",
	]
	imports = [
		"src",
	]
	enable_mypy = false
}`,
		},
		{
			name: "py_library with data",
			bazel: `py_library(
	name = "lib_with_data",
	srcs = ["lib.py"],
	data = [
		":local_tool_data",
		"//other/pkg:tool_test_data",
	],
)

py_library(
	name = "lib_with_skipped_data",
	srcs = ["typed.py"],
	# @bazel2gn:skip
	data = ["py.typed"],
)`,
			wantGN: `python_library("lib_with_data") {
	sources = [
		"lib.py",
	]
	data_deps = [
		":local_tool_data",
		"//other/pkg:tool_test_data",
	]
	enable_mypy = false
}
python_library("lib_with_skipped_data") {
	sources = [
		"typed.py",
	]
	enable_mypy = false
}`,
		},
		{
			name: "Empty list attributes",
			bazel: `fx_cc_library(
	name = "has_empty_lists",
	# 'configs' has special handling so test both it and another attribute.
	configs = [],
	srcs = [],
)
`,
			wantGN: `static_library("has_empty_lists") {
	configs += [
	]
	sources = [
	]
}`,
		},
		{
			name: "Aliases",
			bazel: `alias(
	name = "alias_name",
	actual = ":actual_target",
)`,
			wantGN: `group("alias_name") {
	public_deps = [
		":actual_target",
	]
}`,
		},
		{
			name: "AliasesSelect",
			bazel: `alias(
	name = "alias_name",
	actual = select({
		"@platforms//os:fuchsia": ":actual_target_fuchsia",
		"//conditions:default": ":actual_target_default",
	}),
)`,
			wantGN: `group("alias_name") {
	if (is_fuchsia) {
		public_deps = [
			":actual_target_fuchsia",
		]
	} else {
		public_deps = [
			":actual_target_default",
		]
	}
}`,
		},
		{
			name: "fuchsia_structured_config_rust_lib",
			bazel: `load("//build/bazel/rules/components:structured_config.bzl", "fuchsia_structured_config_rust_lib")

fuchsia_structured_config_rust_lib(
	name = "my_component_config",
	cm_label = ":manifest",
)

fuchsia_structured_config_rust_lib(
	name = "my_test_config",
	testonly = True,
	cm_label = ":test_manifest",
	crate_name = "my_crate",
	visibility = ["//visibility:public"],
)`,
			wantGN: `fuchsia_structured_config_rust_lib("my_component_config") {
	cm_label = ":manifest"
}
fuchsia_structured_config_rust_lib("my_test_config") {
	testonly = true
	cm_label = ":test_manifest"
	name = "my_crate"
	visibility = [
		"*",
	]
}`,
		},
		{
			name: "fuchsia_structured_config_cpp_elf_lib",
			bazel: `load("//build/bazel/rules/components:structured_config.bzl", "fuchsia_structured_config_cpp_elf_lib")

fuchsia_structured_config_cpp_elf_lib(
	name = "my_component_config",
	cm_label = ":manifest",
)

fuchsia_structured_config_cpp_elf_lib(
	name = "my_test_config",
	testonly = True,
	cm_label = ":test_manifest",
	fidl_library_name = "my.fidl.config",
	namespace = "my_ns",
	visibility = ["//visibility:public"],
)`,
			wantGN: `fuchsia_structured_config_cpp_elf_lib("my_component_config") {
	cm_label = ":manifest"
}
fuchsia_structured_config_cpp_elf_lib("my_test_config") {
	testonly = true
	cm_label = ":test_manifest"
	fidl_library_name = "my.fidl.config"
	namespace = "my_ns"
	visibility = [
		"*",
	]
}`,
		},
		{
			name: "Bazel-only rules with no GN equivalent",
			bazel: `exports_files(["meta/foo.cml"])

fx_packaged_binary(
	name = "foo_packaged_bin",
	binary = ":foo_bin",
	binary_name = "foo",
)

fx_test_component(
	name = "foo-test-component",
	compiled_manifest = ":foo-manifest",
	deps = [":foo_packaged_bin"],
)

# Not referenced by an fx_package with test_components.
fx_test_component(
	name = "unpackaged-test-component",
	compiled_manifest = ":foo-manifest",
)

fx_package(
	name = "foo-package",
	package_name = "foo",
	components = [":foo-component"],
)

fx_package(
	name = "foo-test-package",
	package_name = "foo-test",
	test_components = [
		# @bazel2gn:skip
		":foo-test-component",
	],
)

# @bazel2gn:skip
fx_package(
	name = "skipped-test-package",
	test_components = [":foo-test-component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-test-package",
)`,
			wantGN: "",
		},
		{
			name: "fx_component_manifest and fx_component",
			bazel: `fx_component_manifest(
	name = "manifest",
	component_name = "my-component",
	includes = [
		"//sdk/lib/syslog:client.shard",
		"//sdk/lib/inspect:client.shard.cml",
	],
	manifest = ":meta/my_component.cml",
)

fx_component(
	name = "component",
	check_includes = False,
	compiled_manifest = ":manifest",
	visibility = ["//bundles/assembly:__subpackages__"],
	deps = ["//src/starnix/containers:default_init"],
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	component_name = "my-component"
	manifest = "meta/my_component.cml"
}
fuchsia_component("component") {
	check_includes = false
	cm_label = ":manifest"
	visibility = [
		":*",
		"//bundles/assembly/*",
	]
	deps = [
		"//src/starnix/containers:default_init",
	]
}`,
		},
		{
			name: "Ignored unittest targets",
			bazel: `fx_unittest_component(
	name = "foo-test-component",
	component_name = "foo-test",
	binary = ":foo_bin",
)`,
			wantGN: "",
		},
		{
			name: "fx_unittest_package",
			bazel: `fx_unittest_package(
	name = "foo-test",
	package_name = "foo-tests",
	unit_tests = [":foo_bin"],
	max_log_severity = "ERROR",
	min_log_severity = "TRACE",
	tags = ["manual"],
	visibility = ["//src/foo:__pkg__"],
)`,
			wantGN: `fuchsia_unittest_package("foo-test") {
	package_name = "foo-tests-gn"
	component_name = "foo-tests"
	deps = [
		":foo_bin",
	]
	test_specs = {
		log_settings = {
			max_severity = "ERROR"
			min_severity = "TRACE"
		}
	}
	visibility = [
		":*",
		"//src/foo:*",
	]
}`,
		},
		{
			name: "fx_unittest_package without package_name",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = ["//src/foo:foo_bin"],
)`,
			wantGN: `fuchsia_unittest_package("foo-test") {
	package_name = "foo-test-gn"
	component_name = "foo-test"
	deps = [
		"//src/foo:foo_bin",
	]
}`,
		},
		{
			name: "fx_unittest_package with parallel",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	max_log_severity = "ERROR",
	parallel = 4,
)`,
			wantGN: `fuchsia_unittest_package("foo-test") {
	package_name = "foo-test-gn"
	component_name = "foo-test"
	deps = [
		":foo_bin",
	]
	test_specs = {
		log_settings = {
			max_severity = "ERROR"
		}
		parallel = 4
	}
}`,
		},
		{
			name: "fx_unittest_package with zero parallel",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	parallel = 0,
)`,
			wantGN: `fuchsia_unittest_package("foo-test") {
	package_name = "foo-test-gn"
	component_name = "foo-test"
	deps = [
		":foo_bin",
	]
}`,
		},
		{
			name: "fx_unittest_package with package_resolution_timeout_secs",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	package_resolution_timeout_secs = 660,
)`,
			wantGN: `fuchsia_unittest_package("foo-test") {
	package_name = "foo-test-gn"
	component_name = "foo-test"
	deps = [
		":foo_bin",
	]
	test_specs = {
		package_resolution_timeout_secs = 660
	}
}`,
		},
		{
			name: "fx_unittest_package with zero package_resolution_timeout_secs",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	package_resolution_timeout_secs = 0,
)`,
			wantGN: `fuchsia_unittest_package("foo-test") {
	package_name = "foo-test-gn"
	component_name = "foo-test"
	deps = [
		":foo_bin",
	]
}`,
		},
		{
			name: "fx_unittest_package with create_no_exception_channel",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	max_log_severity = "ERROR",
	create_no_exception_channel = True,
)`,
			wantGN: `fuchsia_unittest_package("foo-test") {
	package_name = "foo-test-gn"
	component_name = "foo-test"
	deps = [
		":foo_bin",
	]
	test_specs = {
		log_settings = {
			max_severity = "ERROR"
		}
		create_no_exception_channel = true
	}
}`,
		},
		{
			name: "fx_unittest_package with create_no_exception_channel false",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	create_no_exception_channel = False,
)`,
			wantGN: `fuchsia_unittest_package("foo-test") {
	package_name = "foo-test-gn"
	component_name = "foo-test"
	deps = [
		":foo_bin",
	]
}`,
		},
		{
			name: "fx_unittest_package with multiple unit tests and parallel",
			bazel: `fx_unittest_package(
	name = "foo-test",
	package_name = "foo-tests",
	unit_tests = [
		":foo_test",
		"//src/foo/bar:bar_test",
	],
	parallel = 2,
)`,
			wantGN: `fuchsia_unittest_component("foo-test.foo_test.component") {
	component_name = "foo_test"
	visibility = [ ":*" ]
	deps = [
		":foo_test",
	]
}
fuchsia_unittest_component("foo-test.bar_test.component") {
	component_name = "bar_test"
	visibility = [ ":*" ]
	deps = [
		"//src/foo/bar:bar_test",
	]
}
fuchsia_test_package("foo-test") {
	package_name = "foo-tests-gn"
	test_components = [
		":foo-test.foo_test.component",
		":foo-test.bar_test.component",
	]
	test_specs = {
		parallel = 2
	}
}`,
		},
		{
			name: "fx_unittest_package with multiple unit tests",
			bazel: `fx_unittest_package(
	name = "foo-test",
	package_name = "foo-tests",
	unit_tests = [
		":foo_test",
		"//src/foo/bar:bar_test",
	],
)`,
			wantGN: `fuchsia_unittest_component("foo-test.foo_test.component") {
	component_name = "foo_test"
	visibility = [ ":*" ]
	deps = [
		":foo_test",
	]
}
fuchsia_unittest_component("foo-test.bar_test.component") {
	component_name = "bar_test"
	visibility = [ ":*" ]
	deps = [
		"//src/foo/bar:bar_test",
	]
}
fuchsia_test_package("foo-test") {
	package_name = "foo-tests-gn"
	test_components = [
		":foo-test.foo_test.component",
		":foo-test.bar_test.component",
	]
}`,
		},
		{
			name: "fx_unittest_package with skipped unit test",
			bazel: `fx_unittest_package(
	name = "foo-test",
	package_name = "foo-tests",
	unit_tests = [
		":foo_test",
		# @bazel2gn:skip
		":foo_nostd_test",
	],
)`,
			wantGN: `fuchsia_unittest_package("foo-test") {
	package_name = "foo-tests-gn"
	component_name = "foo-tests"
	deps = [
		":foo_test",
	]
}`,
		},
		{
			name: "host_go_test",
			bazel: `host_go_test(
	name = "foo_test",
	srcs = ["foo_test.go"],
	binary_name = "foo_test_bin",
	embed = [":foo"],
	size = "small",
	test_args = ["--foo"],
	timeout = "10m",
)`,
			wantGN: `if (is_host) {
	go_test("foo_test") {
		sources = [
			"foo_test.go",
		]
		embed = [
			":foo",
		]
		args = [
			"--foo",
		]
		timeout = "10m"
	}
}`,
		},
		{
			name: "host_rustc_test",
			bazel: `host_rustc_test(
	name = "foo_test",
	srcs = ["src/lib.rs"],
	crate_root = "src/lib.rs",
	edition = "2024",
	test_args = ["--foo"],
)`,
			wantGN: `if (is_host) {
	rustc_test("foo_test") {
		sources = [
			"src/lib.rs",
		]
		source_root = "src/lib.rs"
		edition = "2024"
		args = [
			"--foo",
		]
	}
}`,
		},
		{
			name: "host_go_test with target_compatible_with",
			bazel: `host_go_test(
	name = "foo_test",
	srcs = ["foo_test.go"],
	target_compatible_with = ["@platforms//os:fuchsia"],
)`,
			wantGN: `if (is_fuchsia && is_host) {
	go_test("foo_test") {
		sources = [
			"foo_test.go",
		]
	}
}`,
		},
		{
			name: "Ignored host test rules",
			bazel: `wrap_host_rust_test(
	name = "foo_host_test",
	test = ":foo_test",
)

wrap_host_rust_test(
	name = "foo_wrapped_rust_test",
	binary_name = "foo_rust_test",
)

host_cc_test(
	name = "foo_cc_test",
	srcs = ["foo_test.cc"],
)

host_py_test(
	name = "foo_py_test",
	main = "foo_test.py",
)

host_shac_test(
	name = "foo_shac_test",
	srcs = ["foo_test.star"],
)

host_test(
	name = "foo_test",
	binary = ":foo_bin",
)

host_test_data_product_bundle(
	name = "foo_pb_data",
	product_bundle = ":pb",
)

python_mobly_test(
	name = "foo_mobly_test",
	environments = ["//build/testing/environments:aemu_env"],
	libraries = [":foo_lib"],
	main = "foo_mobly_test.py",
	params_source = "params.yaml",
)`,
			wantGN: "",
		},
		{
			name: "Ignored fidl_curry_library rule",
			bazel: `load("//build/vx:fidl_curry_library.bzl", "fidl_curry_library")

fidl_curry_library(
	name = "fuchsia_example",
	facets = ["types", "coding_table", "server"],
	fidl_crate_name = "fidl_fuchsia_example",
	fidl_json = ":fuchsia.example",
	namespace = "FidlGen.Fuchsia.Example",
	visibility = ["//sdk/vx:clients"],
)`,
			wantGN: "",
		},
		{
			name: "Rust proto library",
			bazel: `load("//tools/protobuf:rust_proto_library.bzl", "rust_proto_library")

rust_proto_library(
	name = "simple_proto",
	srcs = ["src/simple.proto"],
	packages = ["fuchsia.simple"],
	visibility = [":__pkg__"],
)

rust_proto_library(
	name = "foo_proto",
	srcs = [
		"//third_party/foo/protos:a.proto",
		"//third_party/foo/protos:b.proto",
	],
	packages = [
		"foo.protos",
		"google.protobuf",
	],
	include_dirs = ["//third_party/foo"],
	proto_deps = ["//third_party/foo/protos:imported_protos"],
	deps = ["//third_party/rust_crates/vendor:bytes"],
)`,
			wantGN: `rust_proto_library("simple_proto") {
	sources = [
		"src/simple.proto",
	]
	packages = [
		"fuchsia.simple",
	]
	visibility = [
		":*",
	]
}
rust_proto_library("foo_proto") {
	sources = [
		"//third_party/foo/protos/a.proto",
		"//third_party/foo/protos/b.proto",
	]
	packages = [
		"foo.protos",
		"google.protobuf",
	]
	include_dirs = [
		"//third_party/foo",
	]
	deps = [
		"//third_party/rust_crates:bytes",
	]
}`,
		},
		{
			name: "Measure tapes",
			bazel: `load("//tools/fidl/measure-tape:measure_tape.bzl", "measure_tape")

measure_tape(
	name = "hlcpp_measure_tape_for_foo",
	fidls = [
		":fuchsia.foo",
		"//sdk/fidl/fuchsia.math",
	],
	target_binding = "hlcpp",
	target_types = [
		"fuchsia.foo/Foo",
		"fuchsia.foo/Bar",
	],
)

measure_tape(
	name = "rust_measure_tape_for_foo",
	fidls = ["//sdk/fidl/fuchsia.foo"],
	target_binding = "rust",
	target_types = ["fuchsia.foo/Foo"],
	testonly = True,
	visibility = ["//visibility:public"],
)`,
			wantGN: `measure_tape("hlcpp_measure_tape_for_foo") {
	fidls = [
		":fuchsia.foo",
		"//sdk/fidl/fuchsia.math",
	]
	target_binding = "hlcpp"
	target_types = [
		"fuchsia.foo/Foo",
		"fuchsia.foo/Bar",
	]
}
measure_tape("rust_measure_tape_for_foo") {
	fidls = [
		"//sdk/fidl/fuchsia.foo",
	]
	target_binding = "rust"
	target_types = [
		"fuchsia.foo/Foo",
	]
	testonly = true
	visibility = [
		"*",
	]
}`,
		},
		{
			name: "ICU and intl_strings targets",
			bazel: `load("//build/bazel/rules/icu:icu_executable.bzl", "icu_executable")
load("//build/bazel/rules/icu:icu_fuchsia_component.bzl", "icu_fuchsia_component")
load("//build/bazel/rules/icu:icu_fuchsia_package.bzl", "icu_fuchsia_package")
load("//build/bazel/rules/icu:icu_group.bzl", "icu_group")
load("//build/bazel/rules/icu:icu_source_set.bzl", "icu_source_set")
load("//build/bazel/rules/icu:third_party_icu_headers.bzl", "third_party_icu_headers")
load("//build/bazel/rules/intl:intl_strings.bzl", "intl_strings")

third_party_icu_headers(
	name = "icu_headers",
	headers = [
		"third_party/icu/source/common/unicode/ucnv.h",
		"third_party/icu/source/i18n/unicode/msgfmt.h",
	],
	icu_assembly = True,
)

intl_strings(
	name = "l10n",
	library = "fuchsia.intl.l10n",
	output_locales = [
		"en",
		"fr",
	],
	same_dir_locales = False,
	source = ":strings.xml",
	source_locale = "en",
)

icu_source_set(
	name = "lib",
	srcs = [
		"run.cc",
		"run.h",
	],
	hdrs = ["public.h"],
	alwayslink = True,
	includes = ["include"],
	copts = ["-Wno-conversion"],
	icu_deps = [":icu_headers"],
	icu_public_deps = ["//src/lib/intl/lookup/cpp:lib"],
	implementation_deps = ["//sdk/lib/syslog/cpp"],
	deps = [
		":fuchsia.intl.l10n_hlcpp",
		"@com_google_googletest//:gtest_prod",
	],
)

icu_executable(
	name = "bin",
	srcs = ["main.cc"],
	output_name = "my_icu_bin",
	icu_deps = [":lib"],
	icu_public_deps = ["//src/intl/intl_services:lib"],
	deps = ["//sdk/lib/syslog/cpp"],
)

icu_fuchsia_component(
	name = "component",
	component_name = "my-icu-component",
	includes = ["//sdk/lib/syslog:client.shard"],
	manifest = ":meta/my_icu_component.cml",
	icu_deps = [
		":bin",
		"//src/lib/icu:icudtl",
	],
	deps = [":l10n_l10n_assets"],
)

icu_fuchsia_package(
	name = "pkg",
	package_name = "my-icu-pkg",
	components = [":extra_component"],
	icu_components = [":component"],
	icu_resources = [":extra_icu_res"],
	renamed_subpackages = {
		"tzdata": "//src/lib/icu/tzdata:icu_tzdata_renamed_package",
	},
	resources = [":config_values"],
	subpackages = ["//src/lib/icu/tzdata:icu_tzdata_package"],
	validate_elf_binaries = False,
	validate_structured_config = True,
)

icu_group(
	name = "all",
	icu_deps = [":pkg"],
	icu_public_deps = [":lib"],
	public_deps = [":l10n"],
)`,
			wantGN: `third_party_icu_headers("icu_headers") {
	headers = [
		"third_party/icu/source/common/unicode/ucnv.h",
		"third_party/icu/source/i18n/unicode/msgfmt.h",
	]
	icu_assembly = true
}
intl_strings("l10n") {
	library = "fuchsia.intl.l10n"
	output_locales = [
		"en",
		"fr",
	]
	same_dir_locales = false
	source = "strings.xml"
	source_locale = "en"
}
icu_source_set("lib") {
	sources = [
		"run.cc",
		"run.h",
	]
	public = [
		"public.h",
	]
	configs += [
		"//build/config:Wno-conversion",
	]
	icu_deps = [
		":icu_headers",
	]
	icu_public_deps = [
		"//src/lib/intl/lookup/cpp:lib",
	]
	deps = [
		"//sdk/lib/syslog/cpp",
	]
	public_deps = [
		":fuchsia.intl.l10n_hlcpp",
		"//third_party/googletest:gtest_prod",
	]
}
icu_executable("bin") {
	sources = [
		"main.cc",
	]
	output_name = "my_icu_bin"
	icu_deps = [
		":lib",
	]
	icu_public_deps = [
		"//src/intl/intl_services:lib",
	]
	deps = [
		"//sdk/lib/syslog/cpp",
	]
}
icu_fuchsia_component("component") {
	component_name = "my-icu-component"
	manifest = "meta/my_icu_component.cml"
	icu_deps = [
		":bin",
		"//src/lib/icu:icudtl",
	]
	deps = [
		":l10n_l10n_assets",
	]
}
icu_fuchsia_package("pkg") {
	package_name = "my-icu-pkg"
	icu_deps = [
		":component",
		":extra_icu_res",
	]
	deps = [
		":extra_component",
		":config_values",
	]
	subpackages = [
		"//src/lib/icu/tzdata:icu_tzdata_package",
	]
	renameable_subpackages = [
		{
			name = "tzdata"
			package = "//src/lib/icu/tzdata:icu_tzdata_renamed_package"
		},
	]
	disable_elf_binaries_checks = true
	validate_structured_config = true
}
icu_group("all") {
	icu_deps = [
		":pkg",
	]
	icu_public_deps = [
		":lib",
	]
	public_deps = [
		":l10n",
	]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestDictConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "zither_fidl_library with zither",
			bazel: `load("//build/bazel/rules/fidl:fidl_library.bzl", "zither_fidl_library")

zither_fidl_library(
    name = "zbi",
    srcs = [
        "board.fidl",
        "cpu.fidl",
        "driver-config.fidl",
        "graphics.fidl",
        "kernel.fidl",
        "memory.fidl",
        "overview.fidl",
        "partition.fidl",
        "reboot.fidl",
        "secure-entropy.fidl",
        "zbi.fidl",
    ],
    enable_zither = True,
    experimental_flags = ["zx_c_types"],
    visibility = ["//visibility:public"],
    zither = {
        "c": {
            # The C backend is used to generate checked-in headers within this
            # include namespace.
            "output_namespace": "lib/zbi-format",
        },
    },
)
`,
			wantGN: `fidl("zbi") {
	sources = [
		"board.fidl",
		"cpu.fidl",
		"driver-config.fidl",
		"graphics.fidl",
		"kernel.fidl",
		"memory.fidl",
		"overview.fidl",
		"partition.fidl",
		"reboot.fidl",
		"secure-entropy.fidl",
		"zbi.fidl",
	]
	enable_zither = true
	experimental_flags = [
		"zx_c_types",
	]
	visibility = [
		"*",
	]
	zither = {
		c = {
			output_namespace = "lib/zbi-format"
		}
	}
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestTargetCompatibleWith(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "HOST_CONSTRAINTS",
			bazel: `
load("@platforms//host:constraints.bzl", "HOST_CONSTRAINTS")

go_binary(
	name = "host_tool",
	srcs = [
		"main.go",
	],
	target_compatible_with = HOST_CONSTRAINTS,
)`,
			wantGN: `if (is_host) {
	go_binary("host_tool") {
		sources = [
			"main.go",
		]
	}
}`,
		},
		{
			name: "HOST_OS_CONSTRAINTS",
			bazel: `
load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")

go_binary(
	name = "host_tool",
	srcs = [
		"main.go",
	],
	target_compatible_with = HOST_OS_CONSTRAINTS,
)`,
			wantGN: `if (is_host) {
	go_binary("host_tool") {
		sources = [
			"main.go",
		]
	}
}`,
		},
		{
			// Due to the current limited options in `bazelConstraintsToGNConditions`,
			// the Fuchsia condition is duplicated to exercise the list logic.
			name: "list of constraints",
			bazel: `
go_binary(
	name = "constrained_tool",
	srcs = [
		"main.go",
	],
	target_compatible_with = [
		"@platforms//os:fuchsia",
		"@platforms//os:fuchsia",
	],
)`,
			wantGN: `if (is_fuchsia && is_fuchsia) {
	go_binary("constrained_tool") {
		sources = [
			"main.go",
		]
	}
}`,
		},
		{
			name: "starnix linux flavor and cpu constraints",
			bazel: `
fx_cc_binary(
	name = "starnix_arm_bin",
	srcs = [
		"main.cc",
	],
	target_compatible_with = [
		"//build/bazel/platforms:linux_flavor_starnix",
		"@platforms//cpu:arm",
	],
)`,
			wantGN: `if (is_linux && !is_host && current_cpu == "arm") {
	executable("starnix_arm_bin") {
		sources = [
			"main.cc",
		]
	}
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestTargetCompatibleWithErrors(t *testing.T) {
	for _, tc := range []struct {
		name  string
		bazel string
	}{
		{
			name: "unexpected target_compatible_with variable",
			bazel: `
go_binary(
	name = "host_tool",
	srcs = [
		"main.go",
	],
	target_compatible_with = UNSUPPORTED_CONSTRAINTS,
)`,
		},
		{
			name: "list of constraints not supported yet",
			bazel: `
go_binary(
	name = "host_tool",
	srcs = [
		"main.go",
	],
	target_compatible_with = [
		"@platforms//os:linux",
		"@platforms//cpu:x86_64",
	],
)`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			_, err := bazelToGN(f)
			if err == nil {
				t.Errorf("Unexpected success converting Bazel targets. Bazel source:\n%s", tc.bazel)
			}
		})
	}
}

func TestFileLevelConstants(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "simple",
			bazel: `zbi_sources = [
		"board.fidl",
		"cpu.fidl",
]

fidl_library(
    name = "zbi",
    srcs = zbi_sources,
)
`,
			wantGN: `zbi_sources = [
	"board.fidl",
	"cpu.fidl",
]

# To avoid "Assignment had no effect" from GN.
# It's possible this variable is only used in if conditions (e.g. is_host).
not_needed([ "zbi_sources" ])

fidl("zbi") {
	sources = zbi_sources
}`,
		},
		{
			name: "is_host guards",
			bazel: `load("@platforms//host:constraints.bzl", "HOST_CONSTRAINTS")

_COMMON_SOURCES = [
	"foo.go",
	"bar.go",
]

go_library(
	name = "lib1",
	srcs = _COMMON_SOURCES,
	target_compatible_with = HOST_CONSTRAINTS,
)

go_library(
	name = "lib2",
	srcs = _COMMON_SOURCES,
	target_compatible_with = HOST_CONSTRAINTS,
)`,
			wantGN: `_COMMON_SOURCES = [
	"foo.go",
	"bar.go",
]

# To avoid "Assignment had no effect" from GN.
# It's possible this variable is only used in if conditions (e.g. is_host).
not_needed([ "_COMMON_SOURCES" ])

if (is_host) {
	go_library("lib1") {
		sources = _COMMON_SOURCES
	}
}
if (is_host) {
	go_library("lib2") {
		sources = _COMMON_SOURCES
	}
}`,
		},
		{
			name: "visibility transform of file variable",
			bazel: `# @bazel2gn:transformer=visibility
_foo_visibility = [
		"//bar:__pkg__",
		"//baz:__subpackages__",
	]`,
			wantGN: `_foo_visibility = [
	"//bar:*",
	"//baz/*",
]

# To avoid "Assignment had no effect" from GN.
# It's possible this variable is only used in if conditions (e.g. is_host).
not_needed([ "_foo_visibility" ])
`,
		},
		{
			name: "top-level deps assignment rust crate rewriting",
			bazel: `
# @bazel2gn:transformer=deps
FOO_DEPS = [
	"//third_party/rust_crates/vendor:lock_api",
]`,
			wantGN: `FOO_DEPS = [
	"//third_party/rust_crates:lock_api",
]

# To avoid "Assignment had no effect" from GN.
# It's possible this variable is only used in if conditions (e.g. is_host).
not_needed([ "FOO_DEPS" ])
`,
		}, {
			name: "target transformer annotation rust crate rewriting",
			bazel: `
rustc_library(
	name="herp",
	# @bazel2gn:transformer=deps
	derps = [
		"//third_party/rust_crates/vendor:lock_api",
	],
)`,
			wantGN: `rustc_library("herp") {
	derps = [
		"//third_party/rust_crates:lock_api",
	]
}`,
		}, {
			name: "target transformer annotation suffix rust crate rewriting",
			bazel: `
rustc_library(
	name="herp",
	derps = ["//third_party/rust_crates/vendor:lock_api"], # @bazel2gn:transformer=deps
)`,
			wantGN: `rustc_library("herp") {
	derps = [
		"//third_party/rust_crates:lock_api",
	]
}`,
		}, {
			name: "rustc_dylib",
			bazel: `
rustc_dylib(
	name = "foo_dylib",
	srcs = ["src/lib.rs"],
	build_flags = ["//build/config/rust:bootfs"],
	crate_features = ["bar"],
	crate_name = "foo",
	output_name = "foo_rust",
	target_compatible_with = ["@platforms//os:fuchsia"],
	with_unit_tests = True,
	deps = ["//third_party/rust_crates/vendor:anyhow"],
)`,
			wantGN: `if (is_fuchsia) {
	rustc_dylib("foo_dylib") {
		sources = [
			"src/lib.rs",
		]
		configs += [
			"//build/config/rust:bootfs",
		]
		features = [
			"bar",
		]
		crate_name = "foo"
		output_name = "foo_rust"
		with_unit_tests = true
		deps = [
			"//third_party/rust_crates:anyhow",
		]
	}
}`,
		}, {
			name: "rustc_cdylib",
			bazel: `
rustc_cdylib(
	name = "foo_cdylib",
	srcs = ["src/lib.rs"],
	hdrs = ["include/foo.h"],
	build_flags = ["//build/config/rust:bootfs"],
	crate_features = ["bar"],
	crate_name = "foo",
	disable_clippy = True,
	edition = "2024",
	link_deps = [":c_helper"],
	output_name = "foo_rust",
	proc_macro_deps = [":my_macro"],
	public_deps = [":c_api"],
	tags = ["assert_no_deps=//sdk/lib/fdio"],
	target_compatible_with = ["@platforms//os:fuchsia"],
	validations = [":validate"],
	deps = ["//third_party/rust_crates/vendor:anyhow"],
)`,
			wantGN: `if (is_fuchsia) {
	rustc_cdylib("foo_cdylib") {
		sources = [
			"src/lib.rs",
		]
		public = [
			"include/foo.h",
		]
		configs += [
			"//build/config/rust:bootfs",
		]
		features = [
			"bar",
		]
		crate_name = "foo"
		disable_clippy = true
		edition = "2024"
		link_deps = [
			":c_helper",
		]
		output_name = "foo_rust"
		proc_macro_deps = [
			":my_macro",
		]
		public_deps = [
			":c_api",
		]
		assert_no_deps = [
			"//sdk/lib/fdio",
		]
		validations = [
			":validate",
		]
		deps = [
			"//third_party/rust_crates:anyhow",
		]
	}
}`,
		}, {
			name: "fuchsia_cc_dso and fuchsia_rust_dso",
			bazel: `
fuchsia_cc_dso(
	name = "async_cc_dso",
	is_async = True,
	srcs = ["main.cc"],
	aspect_hints = [":expect_syslog"],
	build_flags = ["//build/config:all_source"],
	disable_build_flags = ["//build/config:no_rtti"],
	disable_instrumentation = True,
	linkopts = ["-Wl,-z,defs"],
	output_name = "custom_async_dso",
	deps = ["//zircon/system/ulib/zx"],
)

fuchsia_cc_dso(
	name = "sync_cc_dso",
	is_async = False,
	srcs = ["sync_main.cc"],
)

fuchsia_rust_dso(
	name = "my_rust_dso",
	srcs = ["src/lib.rs"],
	edition = "2024",
	output_name = "custom_rust_dso",
	deps = ["//sdk/rust/zx"],
)`,
			wantGN: `fuchsia_cc_dso("async_cc_dso") {
	async = true
	sources = [
		"main.cc",
	]
	configs += [
		"//build/config:all_source",
	]
	configs -= [
		"//build/config:no_rtti",
	]
	exclude_toolchain_tags = [ "instrumented" ]
	ldflags = [
		"-Wl,-z,defs",
	]
	output_name = "custom_async_dso"
	deps = [
		"//zircon/system/ulib/zx",
	]
	deps += [
		":expect_syslog",
	]
}
fuchsia_cc_dso("sync_cc_dso") {
	async = false
	sources = [
		"sync_main.cc",
	]
}
fuchsia_rust_dso("my_rust_dso") {
	sources = [
		"src/lib.rs",
	]
	edition = "2024"
	output_name = "custom_rust_dso"
	deps = [
		"//sdk/rust/zx",
	]
}`,
		}, {
			name: "rustc_staticlib",
			bazel: `
rustc_staticlib(
	name = "core",
	srcs = [
		"src/hooks.rs",
		"src/lib.rs",
	],
	build_flags = ["//build/config/rust:bootfs"],
	compile_data = ["data/config.json"],
	crate_features = ["c_api"],
	crate_name = "heapdump_core",
	crate_root = "src/lib.rs",
	data = [":extra_data"],
	dynamic_libstd = False,
	edition = "2024",
	gn_disable_rustdoc = True,
	gn_quiet_clippy = True,
	link_deps = ["//sdk/lib/fdio"],
	output_name = "heapdump_instrumentation_core",
	proc_macro_deps = ["//third_party/rust_crates/vendor:async-trait"],
	rustc_env = {"FOO_ENV": "1"},
	rustc_flags = ["-Cpanic=abort"],
	target_compatible_with = ["@platforms//os:fuchsia"],
	testonly = True,
	validations = [":bindings_golden"],
	version = "0.1.0",
	visibility = ["//src/performance/memory:__subpackages__"],
	deps = [
		"//sdk/rust/zx",
		"//third_party/rust_crates/vendor:anyhow",
	],
)

rust_static_library(
	name = "raw_staticlib",
	srcs = ["src/lib.rs"],
	edition = "2024",
)`,
			wantGN: `if (is_fuchsia) {
	rustc_staticlib("core") {
		sources = [
			"src/hooks.rs",
			"src/lib.rs",
		]
		configs += [
			"//build/config/rust:bootfs",
		]
		inputs = [
			"data/config.json",
		]
		features = [
			"c_api",
		]
		crate_name = "heapdump_core"
		source_root = "src/lib.rs"
		non_rust_deps = [
			":extra_data",
		]
		dynamic_libstd = false
		edition = "2024"
		disable_rustdoc = true
		quiet_clippy = true
		link_deps = [
			"//sdk/lib/fdio",
		]
		output_name = "heapdump_instrumentation_core"
		proc_macro_deps = [
			"//third_party/rust_crates:async-trait",
		]
		rustenv = [
			"FOO_ENV=1",
		]
		rustflags = [
			"-Cpanic=abort",
		]
		testonly = true
		validations = [
			":bindings_golden",
		]
		version = "0.1.0"
		visibility = [
			":*",
			"//src/performance/memory/*",
		]
		deps = [
			"//sdk/rust/zx",
			"//third_party/rust_crates:anyhow",
		]
	}
}
rustc_staticlib("raw_staticlib") {
	sources = [
		"src/lib.rs",
	]
	edition = "2024"
}`,
		}, {
			name: "rustc_disable_clippy",
			bazel: `
rustc_library(
	name = "foo_lib",
	srcs = ["src/lib.rs"],
	disable_clippy = True,
)

rustc_binary(
	name = "foo_bin",
	srcs = ["src/main.rs"],
	disable_clippy = True,
)

rustc_dylib(
	name = "foo_dylib",
	srcs = ["src/lib.rs"],
	disable_clippy = True,
)

rustc_staticlib(
	name = "foo_staticlib",
	srcs = ["src/lib.rs"],
	disable_clippy = True,
)

rustc_proc_macro(
	name = "foo_macro",
	srcs = ["src/lib.rs"],
	disable_clippy = True,
)

rustc_test(
	name = "foo_test",
	srcs = ["src/main.rs"],
	crate_name = "foo_test_bin",
	disable_clippy = True,
)`,
			wantGN: `rustc_library("foo_lib") {
	sources = [
		"src/lib.rs",
	]
	disable_clippy = true
}
rustc_binary("foo_bin") {
	sources = [
		"src/main.rs",
	]
	disable_clippy = true
}
rustc_dylib("foo_dylib") {
	sources = [
		"src/lib.rs",
	]
	disable_clippy = true
}
rustc_staticlib("foo_staticlib") {
	sources = [
		"src/lib.rs",
	]
	disable_clippy = true
}
rustc_macro("foo_macro") {
	sources = [
		"src/lib.rs",
	]
	disable_clippy = true
}
rustc_test("foo_test") {
	sources = [
		"src/main.rs",
	]
	output_name = "foo_test_bin"
	disable_clippy = true
}`,
		}, {
			name: "ffx_plugin",
			bazel: `
ffx_plugin(
	name = "ffx_foo",
	args_crate_root = "src/foo_args.rs",
	args_deps = ["//third_party/rust_crates/vendor:argh"],
	args_srcs = ["src/foo_args.rs"],
	compile_data = ["data/foo.txt"],
	config_data = ["data/config.json"],
	crate_features = ["bar"],
	data = ["//src/foo:data"],
	disable_clippy = True,
	edition = "2024",
	lint_config = "//build/config/rust/lints:deny_unused_results",
	link_deps = ["//sdk/lib/fdio"],
	plugin_deps = ["//src/developer/ffx/plugins/foo/bar:ffx_foo_bar"],
	proc_macro_deps = ["//third_party/rust_crates/vendor:async-trait"],
	sdk_category = "partner",
	srcs = ["src/lib.rs"],
	version = "0.1.0",
	deps = ["//third_party/rust_crates/vendor:anyhow"],
)

ffx_tool(
	name = "ffx_foo_tool",
	srcs = ["src/main.rs"],
	binary_name = "ffx-foo",
	disable_instrumentation = True,
	edition = "2024",
	deps = [":ffx_foo"],
)

idk_ffx_tool(
	name = "ffx_foo_partner_tool",
	srcs = ["src/main.rs"],
	category = "partner",
	edition = "2024",
	idk_name = "ffx-foo-partner",
	deps = [":ffx_foo"],
)`,
			wantGN: `ffx_plugin("ffx_foo") {
	args_source_root = "src/foo_args.rs"
	args_deps = [
		"//third_party/rust_crates:argh",
	]
	args_sources = [
		"src/foo_args.rs",
	]
	inputs = [
		"data/foo.txt",
	]
	config_data = [
		"data/config.json",
	]
	features = [
		"bar",
	]
	non_rust_deps = [
		"//src/foo:data",
	]
	disable_clippy = true
	edition = "2024"
	lint_config = "//build/config/rust/lints:deny_unused_results"
	link_deps = [
		"//sdk/lib/fdio",
	]
	plugin_deps = [
		"//src/developer/ffx/plugins/foo/bar:ffx_foo_bar",
	]
	proc_macro_deps = [
		"//third_party/rust_crates:async-trait",
	]
	sdk_category = "partner"
	sources = [
		"src/lib.rs",
	]
	version = "0.1.0"
	deps = [
		"//third_party/rust_crates:anyhow",
	]
}`,
		}, {
			name: "rustc_library link_deps",
			bazel: `
rustc_library(
	name = "foo",
	link_deps = [
		"//zircon/system/ulib/sync",
		"//sdk/lib/zxio",  # @bazel2gn:path_overwrite://sdk/lib/zxio:zxio_static
	] + select({
		"@platforms//os:fuchsia": ["//sdk/lib/fdio"],
		"//conditions:default": [],
	}),
	deps = ["//third_party/rust_crates/vendor:anyhow"],
)`,
			wantGN: `rustc_library("foo") {
	link_deps = []
	link_deps += [
		"//zircon/system/ulib/sync",
		"//sdk/lib/zxio:zxio_static",
	]
	if (is_fuchsia) {
		link_deps += [
			"//sdk/lib/fdio",
		]
	}
	deps = [
		"//third_party/rust_crates:anyhow",
	]
}`,
		}, {
			name: "rustc build_flags and disable_build_flags",
			bazel: `
rustc_library(
	name = "foo_lib",
	srcs = ["src/lib.rs"],
	build_flags = [
		"//build/config:optimize_speed",
		":extra_flags",
	],
	disable_build_flags = ["//build/config:default_optimize"],
)

rustc_binary(
	name = "foo_bin",
	srcs = ["src/main.rs"],
	build_flags = ["//build/config/rust:bootfs"],
	disable_build_flags = ["//build/config:werror"],
)

rustc_library(
	name = "foo_conditional_disable",
	srcs = ["src/lib.rs"],
	disable_build_flags = [] if is_debug else ["//build/config:default_optimize"],
)`,
			wantGN: `rustc_library("foo_lib") {
	sources = [
		"src/lib.rs",
	]
	configs += [
		"//build/config:optimize_speed",
		":extra_flags",
	]
	configs -= [
		"//build/config:default_optimize",
	]
}
rustc_binary("foo_bin") {
	sources = [
		"src/main.rs",
	]
	configs += [
		"//build/config/rust:bootfs",
	]
	configs -= [
		"//build/config:werror",
	]
}
rustc_library("foo_conditional_disable") {
	sources = [
		"src/lib.rs",
	]
	if (is_debug) {
		configs -= [
		]
	} else {
		configs -= [
			"//build/config:default_optimize",
		]
	}
}`,
		}, {
			name: "disable_build_flags with branching list concatenation",
			bazel: `
_EXTRA_DISABLED = [":extra"]

rustc_library(
	name = "foo_lib",
	srcs = ["src/lib.rs"],
	disable_build_flags = ["//build/config:werror"] + ([] if is_debug else ["//build/config:default_optimize"]),
)

rustc_binary(
	name = "foo_bin",
	srcs = ["src/main.rs"],
	disable_build_flags = [] if is_debug else (["//build/config:werror"] + ([] if is_host else ["//build/config:default_optimize"])),
)

fx_cc_binary(
	name = "foo_cc",
	srcs = ["main.cc"],
	disable_build_flags = _EXTRA_DISABLED + ["//build/config:werror"] + select({
		"@platforms//os:fuchsia": ["//build/config:default_optimize"],
		"//conditions:default": [],
	}),
)`,
			wantGN: `_EXTRA_DISABLED = [
	":extra",
]

# To avoid "Assignment had no effect" from GN.
# It's possible this variable is only used in if conditions (e.g. is_host).
not_needed([ "_EXTRA_DISABLED" ])

rustc_library("foo_lib") {
	sources = [
		"src/lib.rs",
	]
	configs -= [
		"//build/config:werror",
	]
	if (is_debug) {
		configs -= [
		]
	} else {
		configs -= [
			"//build/config:default_optimize",
		]
	}
}
rustc_binary("foo_bin") {
	sources = [
		"src/main.rs",
	]
	if (is_debug) {
		configs -= [
		]
	} else {
		configs -= [
			"//build/config:werror",
		]
		if (is_host) {
			configs -= [
			]
		} else {
			configs -= [
				"//build/config:default_optimize",
			]
		}
	}
}
executable("foo_cc") {
	sources = [
		"main.cc",
	]
	configs -= _EXTRA_DISABLED
	configs -= [
		"//build/config:werror",
	]
	if (is_fuchsia) {
		configs -= [
			"//build/config:default_optimize",
		]
	} else {
		configs -= [
		]
	}
}`,
		},
	} {
		f := toSyntaxFile(t, tc.bazel)
		gotGN, err := bazelToGN(f)
		if err != nil {
			t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
		}
		if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
			t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
		}
	}
}

func TestIDKConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "IDK C++ source library",
			bazel: `load("//build/bazel/rules/idk:idk_cc_source_library.bzl", "idk_cc_source_library")

idk_cc_source_library(
	name = "foo",
	api_area = "Media",
	category = "partner",
	idk_name = "foobar",
	stable = True,
	hdrs = ["include/lib/foobar/foobar_defs.h"],
	hdrs_for_internal_use = ["path/to/internal.h"],
	public_configs = [":foo_include"],
	deps = ["//path/to/public_deps"],
	implementation_deps = ["//path/to/implementation_deps"],
	visibility = [ "//visibility:public" ],
)
`,
			wantGN: `sdk_source_set("foo") {
	sdk_area = "Media"
	category = "partner"
	sdk_name = "foobar"
	stable = true
	public = [
		"include/lib/foobar/foobar_defs.h",
	]
	sdk_headers_for_internal_use = [
		"path/to/internal.h",
	]
	public += [
		"path/to/internal.h",
	]
	public_configs = [
		":foo_include",
	]
	public_deps = [
		"//path/to/public_deps",
	]
	deps = [
		"//path/to/implementation_deps",
	]
	visibility = [
		"*",
	]
}`,
		},
		{
			name: "IDK C++ source library for Zircon library",
			// This test case should be identical to the one for
			// `idk_cc_source_library()` except for `sdk_publishable` in the
			// expectation and `sdk` the input and expectation.
			bazel: `load("//build/bazel/rules/idk:idk_cc_source_library.bzl", "idk_cc_source_library_zx")

idk_cc_source_library_zx(
	name = "foo",
	api_area = "Media",
	category = "partner",
	idk_name = "foobar",
	stable = True,
	hdrs = ["include/lib/foobar/foobar_defs.h"],
	hdrs_for_internal_use = ["path/to/internal.h"],
	public_configs = [":foo_include"],
	deps = ["//path/to/public_deps"],
	implementation_deps = ["//path/to/implementation_deps"],
	visibility = [ "//visibility:public" ],
)
`,
			wantGN: `zx_library("foo") {
	sdk_area = "Media"
	sdk_publishable = "partner"
	sdk_name = "foobar"
	stable = true
	public = [
		"include/lib/foobar/foobar_defs.h",
	]
	sdk_headers_for_internal_use = [
		"path/to/internal.h",
	]
	public += [
		"path/to/internal.h",
	]
	public_configs = [
		":foo_include",
	]
	public_deps = [
		"//path/to/public_deps",
	]
	deps = [
		"//path/to/implementation_deps",
	]
	visibility = [
		"*",
	]
	sdk = "source"
}`,
		},
		{
			name: "fuchsia_deps",
			bazel: `idk_cc_source_library(
	name = "foo",
	public_deps = ["//sdk/lib/stdcompat"],
	fuchsia_deps = [
		"//zircon/system/ulib/zx",
	],
	non_fuchsia_deps = [
		"//zircon/system/ulib/zx_host",
	],
	fuchsia_implementation_deps = [
		"//zircon/system/ulib/zx_impl",
	],
)
`,
			wantGN: `sdk_source_set("foo") {
	public_deps = [
		"//sdk/lib/stdcompat",
	]
	if (is_fuchsia) {
		public_deps += [
			"//zircon/system/ulib/zx",
		]
	}
	if (!is_fuchsia) {
		public_deps += [
			"//zircon/system/ulib/zx_host",
		]
	}
	if (is_fuchsia) {
		deps += [
			"//zircon/system/ulib/zx_impl",
		]
	}
}`,
		},
		{
			name: "non_idk_implementation_deps",
			bazel: `idk_cc_source_library(
	name = "foo",
	public_deps = ["//sdk/lib/stdcompat"],
	non_idk_implementation_deps = ["//sdk/fidl/zbi:zbi.c.checked-in"],
)
`,
			wantGN: `sdk_source_set("foo") {
	public_deps = [
		"//sdk/lib/stdcompat",
	]
	non_sdk_deps = [
		"//sdk/fidl/zbi:zbi.c.checked-in",
	]
}`,
		},
		{
			name: "Fuchsia and non-Fuchsia source files",
			bazel: `load("//build/bazel/rules/idk:idk_cc_source_library.bzl", "idk_cc_source_library")

list_of_files = ["baz.cc"]
list_of_internal_hdrs = ["include/lib/foobar/internal/internal_baz.h"]

idk_cc_source_library(
	name = "foo",
	api_area = "Developer",
	category = "partner",
	idk_name = "foobar",
	stable = True,
	srcs = ["source.cc"] + list_of_files + select({
		"@platforms//os:fuchsia": ["source_fuchsia.cc"],
		"//conditions:default": ["source_host.cc"],
	}),
	hdrs = ["include/lib/foobar/foobar.h"] + select({
		"@platforms//os:fuchsia": ["include/lib/foobar/foobar_fuchsia.h"],
		"//conditions:default": [],
	}),
	hdrs_for_internal_use = ["include/lib/foobar/internal/internal.h"] + list_of_internal_hdrs + select({
		"@platforms//os:fuchsia": [
			"include/lib/foobar/internal/internal_fuchsia.h",
			"include/lib/foobar/internal/internal_fuchsia_helper.h",
		],
		"//conditions:default": [
			"include/lib/foobar/internal/internal_host.h"
		],
	}),
)
`,
			wantGN: `list_of_files = [
	"baz.cc",
]

# To avoid "Assignment had no effect" from GN.
# It's possible this variable is only used in if conditions (e.g. is_host).
not_needed([ "list_of_files" ])

list_of_internal_hdrs = [
	"include/lib/foobar/internal/internal_baz.h",
]

# To avoid "Assignment had no effect" from GN.
# It's possible this variable is only used in if conditions (e.g. is_host).
not_needed([ "list_of_internal_hdrs" ])

sdk_source_set("foo") {
	sdk_area = "Developer"
	category = "partner"
	sdk_name = "foobar"
	stable = true
	sources = []
	sources += [
		"source.cc",
	]
	sources += list_of_files
	if (is_fuchsia) {
		sources += [
			"source_fuchsia.cc",
		]
	} else {
		sources += [
			"source_host.cc",
		]
	}
	public = []
	public += [
		"include/lib/foobar/foobar.h",
	]
	if (is_fuchsia) {
		public += [
			"include/lib/foobar/foobar_fuchsia.h",
		]
	}
	sdk_headers_for_internal_use = []
	sdk_headers_for_internal_use += [
		"include/lib/foobar/internal/internal.h",
	]
	public += [
		"include/lib/foobar/internal/internal.h",
	]
	sdk_headers_for_internal_use += list_of_internal_hdrs
	public += list_of_internal_hdrs
	if (is_fuchsia) {
		sdk_headers_for_internal_use += [
			"include/lib/foobar/internal/internal_fuchsia.h",
			"include/lib/foobar/internal/internal_fuchsia_helper.h",
		]
		public += [
			"include/lib/foobar/internal/internal_fuchsia.h",
			"include/lib/foobar/internal/internal_fuchsia_helper.h",
		]
	} else {
		sdk_headers_for_internal_use += [
			"include/lib/foobar/internal/internal_host.h",
		]
		public += [
			"include/lib/foobar/internal/internal_host.h",
		]
	}
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestCCConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "Simple C++ targets",
			bazel: `cc_library(
	name = "foo",
	srcs = [
		"path/to/bar.cc",
		"path/to/bar.h",
		"path/to/baz.cc",
		"path/to/foo.cc",
		"yet/another/path/to/foo.cc",
	],
	hdrs = [
		"path/to/baz.h",
		"path/to/foo.h",
	],
	deps = [
		"//path/to:foo",
		"//yet/another/path/to:bar",
	],
	implementation_deps = [
		"//path/to:bar",
	],
	copts = [
		"-Wno-implicit-fallthrough",
	],
	visibility = [
		":__pkg__",
		"//path/to/dir:__subpackages__",
	],
)
`,
			wantGN: `static_library("foo") {
	sources = [
		"path/to/bar.cc",
		"path/to/bar.h",
		"path/to/baz.cc",
		"path/to/foo.cc",
		"yet/another/path/to/foo.cc",
	]
	public = [
		"path/to/baz.h",
		"path/to/foo.h",
	]
	public_deps = [
		"//path/to:foo",
		"//yet/another/path/to:bar",
	]
	deps = [
		"//path/to:bar",
	]
	configs += [
		"//build/config:Wno-implicit-fallthrough",
	]
	visibility = [
		":*",
		"//path/to/dir/*",
	]
}`,
		},
		{
			name: "ldflags with raw_overwrite",
			bazel: `cc_library(
	name = "fdio",
	ldflags = [
		"-Wl,--version-script=sdk/lib/fdio/fdio.ld",  # @bazel2gn:raw_overwrite:"-Wl,--version-script=" + rebase_path("fdio.ld", root_build_dir)
	],
)
`,
			wantGN: `static_library("fdio") {
	ldflags = [
		"-Wl,--version-script=" + rebase_path("fdio.ld", root_build_dir),
	]
}`,
		},
		{
			name: "select in copts to configs",
			bazel: `cc_library(
	name = "foo",
	copts = select({
		"@platforms//os:fuchsia": [ "-Wno-implicit-fallthrough" ],
		"//conditions:default": [],
	}),
)
`,
			wantGN: `static_library("foo") {
	if (is_fuchsia) {
		configs += [
			"//build/config:Wno-implicit-fallthrough",
		]
	}
}`,
		},
		{
			name: "configs append by default",
			bazel: `cc_library(
	name = "configs_append",
	copts = [],
)
`,
			wantGN: `static_library("configs_append") {
	configs += [
	]
}`,
		},
		{
			name: "configs clearing annotation",
			bazel: `cc_library(
	name = "empty_configs",
	copts = [], # @bazel2gn:clear
)
`,
			wantGN: `static_library("empty_configs") {
	configs = [
	]
}`,
		},
		{
			// The generated GN could be invalid because `configs` usually is not empty.
			// TODO(https://fxbug.dev/543568916): This should probably fail since `configs` is
			// never/rarely empty in Fuchsia GN builds.
			name: "configs clearing annotation with non-empty copts",
			bazel: `cc_library(
	name = "clear_configs_with_non_empty_copts",
	copts = [
		"-Wno-implicit-fallthrough",
	], # @bazel2gn:clear
)
`,
			wantGN: `static_library("clear_configs_with_non_empty_copts") {
	configs = [
		"//build/config:Wno-implicit-fallthrough",
	]
}`,
		},
		{
			name: "irrelevant comments are ignored",
			bazel: `cc_library(
	name = "empty_configs",
	copts = [], # this comment does NOT affect bazel2gn
)
`,
			wantGN: `static_library("empty_configs") {
	configs += [
	]
}`,
		},
		{
			name: "comments above are ignored",
			bazel: `cc_library(
	name = "comment_above",
	# @bazel2gn:clear
	copts = [],
)
`,
			wantGN: `static_library("comment_above") {
	configs += [
	]
}`,
		},
		{
			name: "alwayslink = True converts to source_set",
			bazel: `cc_library(
	name = "foo",
	alwayslink = True,
)
`,
			wantGN: `source_set("foo") {
}`,
		},
		{
			name: "alwayslink = False converts to static_library",
			bazel: `cc_library(
	name = "foo",
	alwayslink = False,
)
`,
			wantGN: `static_library("foo") {
}`,
		},
		{
			name: "fx_cc_library_headers deps and implementation_deps",
			bazel: `fx_cc_library_headers(
	name = "headers",
	hdrs = ["include/lib/foo/foo.h"],
	deps = ["//zircon/system/ulib/zx"],
	implementation_deps = ["//path/to:generated_headers"],
)
`,
			wantGN: `library_headers("headers") {
	public = [
		"include/lib/foo/foo.h",
	]
	public_deps = [
		"//zircon/system/ulib/zx",
	]
	deps = [
		"//path/to:generated_headers",
	]
}`,
		},
		{
			name: "fx_cc_library alwayslink = True converts to source_set",
			bazel: `fx_cc_library(
	name = "foo",
	alwayslink = True,
)
`,
			wantGN: `source_set("foo") {
}`,
		},
		{
			name: "fx_cc_library alwayslink = False converts to static_library",
			bazel: `fx_cc_library(
	name = "foo",
	alwayslink = False,
)
`,
			wantGN: `static_library("foo") {
}`,
		},
		{
			name: "fx_cc_binary with build_flags and instrumentation disabled",
			bazel: `fx_cc_binary(
	name = "foo",
	srcs = ["foo.cc"],
	build_flags = [
		"//build/config/fuchsia:no_cpp_standard_library",
		":config",
	],
	disable_build_flags = ["//build/config/linux:implicit-host-libs"],
	disable_instrumentation = True,
	disable_syslog_backend = True,
)
`,
			wantGN: `executable("foo") {
	sources = [
		"foo.cc",
	]
	configs += [
		"//build/config/fuchsia:no_cpp_standard_library",
		":config",
	]
	configs -= [
		"//build/config/linux:implicit-host-libs",
	]
	exclude_toolchain_tags = [ "instrumented" ]
	disable_syslog_backend = true
}`,
		},
		{
			name: "fx_cc_binary disable_instrumentation = False is dropped",
			bazel: `fx_cc_binary(
	name = "foo",
	disable_instrumentation = False,
)
`,
			wantGN: `executable("foo") {
}`,
		},
		{
			name: "fx_cc_library build_flags with path_overwrite",
			bazel: `fx_cc_library(
	name = "foo",
	build_flags = [
		"//build/config:foo",  # @bazel2gn:path_overwrite://build/config:gn_foo
	],
)
`,
			wantGN: `static_library("foo") {
	configs += [
		"//build/config:gn_foo",
	]
}`,
		},
		{
			name: "fx_cc_library friend",
			bazel: `fx_cc_library(
	name = "foo",
	srcs = ["foo.cc"],
	friend = [
		":*",
		"//bar/*",
		"//baz:qux",
	],
)`,
			wantGN: `static_library("foo") {
	sources = [
		"foo.cc",
	]
	friend = [
		":*",
		"//bar/*",
		"//baz:qux",
	]
}`,
		},
		{
			name: "cc_binary linkopts and linkshared",
			bazel: `cc_binary(
	name = "libfoo.so",
	srcs = ["foo.cc"],
	linkopts = ["-nostdlib"],
	linkshared = True,
)

fx_cc_binary(
	name = "bar",
	srcs = ["bar.cc"],
	linkopts = ["-static"],
	linkshared = False,
)
`,
			wantGN: `loadable_module("libfoo.so") {
	output_name = "libfoo"
	sources = [
		"foo.cc",
	]
	ldflags = [
		"-nostdlib",
	]
}
executable("bar") {
	sources = [
		"bar.cc",
	]
	ldflags = [
		"-static",
	]
}`,
		},
		{
			name: "fx_cc_binary and fx_cc_test_binary with gn_output_name",
			bazel: `fx_cc_binary(
	name = "bin",
	srcs = ["main.cc"],
	gn_output_name = "foo_bin",
)

fx_cc_binary(
	name = "libfoo.so",
	srcs = ["foo.cc"],
	linkshared = True,
	gn_output_name = "foo_module",
)

fx_cc_test_binary(
	name = "foo_test_bin",
	srcs = ["foo_test.cc"],
	gn_output_name = "foo_test",
)`,
			wantGN: `executable("bin") {
	sources = [
		"main.cc",
	]
	output_name = "foo_bin"
}
loadable_module("libfoo.so") {
	sources = [
		"foo.cc",
	]
	output_name = "foo_module"
}
cc_test_executable("foo_test_bin") {
	sources = [
		"foo_test.cc",
	]
	output_name = "foo_test"
	testonly = true
	emit_tool_path = false
}`,
		},
		{
			name: "fx_cc_test_binary conversion with implicit and explicit testonly",
			bazel: `fx_cc_test_binary(
	name = "foo_test",
	srcs = ["foo_test.cc"],
	build_flags = [":config"],
	copts = ["-Wno-conversion"],
	disable_build_flags = ["//build/config/linux:implicit-host-libs"],
	disable_instrumentation = True,
	disable_syslog_backend = True,
	linkopts = ["-static"],
	public_configs = [":pub_config"],
	deps = ["//third_party/googletest:gtest_main"],
)

fx_cc_test_binary(
	name = "bar_lto_test",
	testonly = True,
	srcs = ["bar_test.cc"],
	disable_lto = False,
)

fx_unittest_package(
	name = "foo-test-pkg",
	unit_tests = [":foo_test"],
)
`,
			wantGN: `cc_test_executable("foo_test") {
	sources = [
		"foo_test.cc",
	]
	configs += [
		":config",
	]
	configs += [
		"//build/config:Wno-conversion",
	]
	configs -= [
		"//build/config/linux:implicit-host-libs",
	]
	exclude_toolchain_tags = [ "instrumented" ]
	disable_syslog_backend = true
	ldflags = [
		"-static",
	]
	public_configs = [
		":pub_config",
	]
	deps = [
		"//third_party/googletest:gtest_main",
	]
	testonly = true
	emit_tool_path = false
}
cc_test_executable("bar_lto_test") {
	sources = [
		"bar_test.cc",
	]
	disable_lto = false
	testonly = true
	emit_tool_path = false
}
fuchsia_unittest_package("foo-test-pkg") {
	package_name = "foo-test-pkg-gn"
	component_name = "foo-test-pkg"
	deps = [
		":foo_test",
	]
}`,
		},
		{
			name: "fx_cc_source_library_zx platform deps",
			bazel: `fx_cc_source_library_zx(
	name = "zx_lib",
	includes = ["include"],
	deps = ["//zircon/system/ulib/fbl"],
	fuchsia_deps = ["//src/storage/lib/block_client/cpp:interface"],
	non_fuchsia_deps = ["//zircon/system/ulib/fbl:headers"],
	implementation_deps = ["//zircon/system/ulib/fit"],
	fuchsia_implementation_deps = ["//zircon/system/ulib/zx"],
)
`,
			wantGN: `zx_library("zx_lib") {
	includes = [
		"include",
	]
	public_deps = [
		"//zircon/system/ulib/fbl",
	]
	if (is_fuchsia) {
		public_deps += [
			"//src/storage/lib/block_client/cpp:interface",
		]
	}
	if (!is_fuchsia) {
		public_deps += [
			"//zircon/system/ulib/fbl:headers",
		]
	}
	deps = [
		"//zircon/system/ulib/fit",
	]
	if (is_fuchsia) {
		deps += [
			"//zircon/system/ulib/zx",
		]
	}
	sdk = "source"
}`,
		},
		{
			name: "C++ binary includes conversion and library includes omission",
			bazel: `cc_binary(
	name = "cc_bin",
	srcs = ["main.cc"],
	includes = select({
		"@platforms//os:fuchsia": ["fuchsia_inc"],
		"//conditions:default": ["default_inc"],
	}),
)

fx_cc_binary(
	name = "fx_bin",
	srcs = ["main.cc"],
	includes = ["..", "include"],
)

# @bazel2gn:raw_attribute:include_dirs = [ target_gen_dir ]
fx_cc_binary(
	name = "gen_hdr_bin",
	srcs = ["main.cc"],
	# @bazel2gn:skip
	includes = ["."],
)

fx_cc_test_binary(
	name = "test_bin",
	srcs = ["test/foo_test.cc"],
	includes = ["."],
)

fx_cc_library(
	name = "lib",
	srcs = ["lib.cc"],
	hdrs = ["lib.h"],
	includes = ["."],
)`,
			wantGN: `executable("cc_bin") {
	sources = [
		"main.cc",
	]
	if (is_fuchsia) {
		include_dirs = [
			"fuchsia_inc",
		]
	} else {
		include_dirs = [
			"default_inc",
		]
	}
}
executable("fx_bin") {
	sources = [
		"main.cc",
	]
	include_dirs = [
		"..",
		"include",
	]
}
executable("gen_hdr_bin") {
	sources = [
		"main.cc",
	]
	include_dirs = [ target_gen_dir ]
}
cc_test_executable("test_bin") {
	sources = [
		"test/foo_test.cc",
	]
	include_dirs = [
		".",
	]
	testonly = true
	emit_tool_path = false
}
static_library("lib") {
	sources = [
		"lib.cc",
	]
	public = [
		"lib.h",
	]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestZxConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "extra gn expression",
			bazel: `load("//build/bazel/rules/cc:fx_cc_source_library_zx.bzl", "fx_cc_source_library_zx")

fx_cc_source_library_zx(
    name = "cmdline",
    srcs = ["args_parser.cc"],
    hdrs = [
        "include/lib/cmdline/args_parser.h",
        "include/lib/cmdline/optional.h",
        "include/lib/cmdline/status.h",
    ],
    includes = ["include"],
    visibility = ["//visibility:public"],
)
`,
			wantGN: `zx_library("cmdline") {
	sources = [
		"args_parser.cc",
	]
	public = [
		"include/lib/cmdline/args_parser.h",
		"include/lib/cmdline/optional.h",
		"include/lib/cmdline/status.h",
	]
	includes = [
		"include",
	]
	visibility = [
		"*",
	]
	sdk = "source"
}`,
		},
		{
			name: "zx library build_flags",
			bazel: `load("//build/bazel/rules/cc:fx_cc_shared_library_zx.bzl", "fx_cc_shared_library_zx")

fx_cc_shared_library_zx(
    name = "foo",
    srcs = ["foo.cc"],
    build_flags = ["//build/config/fuchsia:static_cpp_standard_library"],
    disable_build_flags = ["//build/config:default_frame_pointers"],
    includes = ["include"],
)
`,
			wantGN: `zx_library("foo") {
	sources = [
		"foo.cc",
	]
	configs += [
		"//build/config/fuchsia:static_cpp_standard_library",
	]
	configs -= [
		"//build/config:default_frame_pointers",
	]
	includes = [
		"include",
	]
	sdk = "shared"
}`,
		},
		{
			name: "zx shared library user_link_flags and shared_lib_name",
			bazel: `load("//build/bazel/rules/cc:fx_cc_shared_library_zx.bzl", "fx_cc_shared_library_zx")

fx_cc_shared_library_zx(
    name = "foo",
    srcs = ["foo.cc"],
    includes = ["include"],
    shared_lib_name = "libcustom.so.1",
    user_link_flags = ["-Wl,-z,defs"],
)
`,
			wantGN: `zx_library("foo") {
	output_name = "libcustom"
	output_extension = "so.1"
	sources = [
		"foo.cc",
	]
	includes = [
		"include",
	]
	ldflags = [
		"-Wl,-z,defs",
	]
	sdk = "shared"
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestZxSharedLibraryConversionErrors(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			name: "additional_linker_inputs",
			bazel: `fx_cc_shared_library_zx(
	name = "foo",
	additional_linker_inputs = ["foo.ld"],
	includes = ["include"],
)`,
			wantErr: `doesn't support attribute "additional_linker_inputs"`,
		},
		{
			name: "allow_use_in_gn",
			bazel: `fx_cc_shared_library_zx(
	name = "foo",
	allow_use_in_gn = True,
	includes = ["include"],
)`,
			wantErr: `doesn't support attribute "allow_use_in_gn"`,
		},
		{
			name: "transitive_features",
			bazel: `fx_cc_shared_library_zx(
	name = "foo",
	includes = ["include"],
	transitive_features = ["-asan"],
)`,
			wantErr: `doesn't support attribute "transitive_features"`,
		},
		{
			name: "lib_prefixed_name_error_names_rule",
			bazel: `fx_cc_shared_library_zx(
	name = "libfoo",
	includes = ["include"],
)`,
			wantErr: `fx_cc_shared_library_zx target "libfoo" without shared_lib_name would produce "liblibfoo.so" in Bazel`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			if _, err := bazelToGN(f); err == nil {
				t.Fatalf("Expected failure converting %s, got nil", tc.name)
			} else if !strings.Contains(err.Error(), tc.wantErr) {
				t.Errorf("Expected error containing %q, got %q", tc.wantErr, err.Error())
			}
		})
	}
}

func TestRustBindgenGoldenConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "rustc_bindgen_golden",
			bazel: `load("//build/bazel/rules/rust:rustc_bindgen.bzl", "rustc_bindgen_golden")

rustc_bindgen_golden(
    name = "foo_bindgen_golden",
    checked_in_source = "src/bindings.rs",
    expect_lints = ["non_camel_case_types"],
    function_allowlist = ["foo_.*"],
    headers = [
        "//sdk/lib/foo/include/lib/foo/foo.h",
        "//sdk/lib/foo/include/lib/foo/bar.h",
    ],
    layout_tests = True,
    notice_year = 2026,
    deps = ["//sdk/lib/foo"],
)
`,
			wantGN: `rustc_bindgen_golden("foo_bindgen_golden") {
	checked_in_source = "src/bindings.rs"
	expect_lints = [
		"non_camel_case_types",
	]
	function_allowlist = [
		"foo_.*",
	]
	headers = [
		"//sdk/lib/foo/include/lib/foo/foo.h",
		"//sdk/lib/foo/include/lib/foo/bar.h",
	]
	layout_tests = true
	notice_year = 2026
	deps = [
		"//sdk/lib/foo",
	]
}`,
		},
		{
			name: "rustc_library with validations",
			bazel: `load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")

rustc_library(
    name = "foo-sys",
    srcs = ["src/lib.rs"],
    edition = "2024",
    validations = [":foo_bindgen_golden"],
)
`,
			wantGN: `rustc_library("foo-sys") {
	sources = [
		"src/lib.rs",
	]
	edition = "2024"
	validations = [
		":foo_bindgen_golden",
	]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestBindLibraryConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "bind_library in the IDK",
			bazel: `load("//build/bazel/rules/bind:bind_library.bzl", "bind_library")

bind_library(
    name = "fuchsia.example",
    src = "fuchsia.example.bind",
    api_area = "Driver SDK",
    category = "partner",
    visibility = ["//src/devices:__subpackages__"],
)
`,
			wantGN: `bind_library("fuchsia.example") {
	source = "fuchsia.example.bind"
	sdk_area = "Driver SDK"
	sdk_category = "partner"
	visibility = [
		":*",
		"//src/devices/*",
	]
}`,
		},
		{
			name: "bind_library with src label and deps",
			bazel: `load("//build/bazel/rules/bind:bind_library.bzl", "bind_library")

bind_library(
    name = "fuchsia.example.child",
    testonly = True,
    src = ":fuchsia.example.child.bind",
    deps = [
        ":fuchsia.example",
        "//src/devices/bind/fuchsia.test",
    ],
)
`,
			wantGN: `bind_library("fuchsia.example.child") {
	testonly = true
	source = "fuchsia.example.child.bind"
	public_deps = [
		":fuchsia.example",
		"//src/devices/bind/fuchsia.test",
	]
}`,
		},
		{
			name: "bind_library with src in another package",
			bazel: `load("//build/bazel/rules/bind:bind_library.bzl", "bind_library")

bind_library(
    name = "fuchsia.example",
    src = "//src/devices/bind/sources:fuchsia.example.bind",
)
`,
			wantGN: `bind_library("fuchsia.example") {
	source = "//src/devices/bind/sources/fuchsia.example.bind"
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestDmlConstantsLibraryConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "basic dml_constants_library",
			bazel: `load("//build/bazel/rules/drivers:dml_constants_library.bzl", "dml_constants_library")

dml_constants_library(
    name = "pci_constants",
    src = "pci.constants.dml",
    visibility = ["//:__subpackages__"],
)
`,
			wantGN: `dml_constants_library("pci_constants") {
	source = "pci.constants.dml"
	visibility = [
		"//*",
	]
}`,
		},
		{
			name: "dml_constants_library with all options and omitted includes",
			bazel: `load("//build/bazel/rules/drivers:dml_constants_library.bzl", "dml_constants_library")

dml_constants_library(
    name = "foo",
    testonly = True,
    src = ":meta/foo.constants.dml",
    crate_name = "my_crate",
    header_path = "dml/custom.h",
    includes = ["//sdk/lib/driver/dml:pci.constants.dml"],
    namespace = "my_ns",
    visibility = ["//src/devices:__subpackages__"],
)
`,
			wantGN: `dml_constants_library("foo") {
	testonly = true
	source = "meta/foo.constants.dml"
	crate_name = "my_crate"
	header_path = "dml/custom.h"
	namespace = "my_ns"
	visibility = [
		":*",
		"//src/devices/*",
	]
}`,
		},
		{
			name: "dml_constants_library with cross-package src and empty namespace",
			bazel: `load("//build/bazel/rules/drivers:dml_constants_library.bzl", "dml_constants_library")

dml_constants_library(
    name = "shared_pci",
    src = "//sdk/lib/driver/dml:pci.constants.dml",
    namespace = "",
)
`,
			wantGN: `dml_constants_library("shared_pci") {
	source = "//sdk/lib/driver/dml/pci.constants.dml"
	namespace = ""
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestFostrFidlConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "fostr_fidl with deps",
			bazel: `load("//src/lib/fostr/build:fostr_fidl.bzl", "fostr_fidl")

fostr_fidl(
    name = "fuchsia.ui.input",
    fidl_target = "//sdk/fidl/fuchsia.ui.input",
    visibility = ["//src/ui:__subpackages__"],
    deps = [
        "//src/lib/fostr/fidl/fuchsia.input",
        "//src/lib/fostr/fidl/fuchsia.math",
    ],
)
`,
			wantGN: `fostr_fidl("fuchsia.ui.input") {
	fidl_target = "//sdk/fidl/fuchsia.ui.input"
	visibility = [
		":*",
		"//src/ui/*",
	]
	deps = [
		"//src/lib/fostr/fidl/fuchsia.input",
		"//src/lib/fostr/fidl/fuchsia.math",
	]
}`,
		},
		{
			name: "fostr_fidl with amendments",
			bazel: `load("//src/lib/fostr/build:fostr_fidl.bzl", "fostr_fidl")

fostr_fidl(
    name = "fuchsia.math",
    testonly = True,
    additional_include = "src/lib/fostr/fidl/fuchsia.math/amendments.h",
    amendments_path = ":amendments.json",
    fidl_target = "//sdk/fidl/fuchsia.math:fuchsia.math",
    template_path = "//src/lib/fostr/build:fostr.fidlmerge",
    public_deps = [":amendments"],
)
`,
			wantGN: `fostr_fidl("fuchsia.math") {
	testonly = true
	additional_include = "src/lib/fostr/fidl/fuchsia.math/amendments.h"
	amendments_path = "amendments.json"
	fidl_target = "//sdk/fidl/fuchsia.math:fuchsia.math"
	template_path = "//src/lib/fostr/build/fostr.fidlmerge"
	public_deps = [
		":amendments",
	]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestAidlConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "aidl with backends, stability, version, hash_files, interfaces, parcelables, and deps",
			bazel: `load("//build/bazel/rules/aidl:aidl.bzl", "aidl")

aidl(
    name = "my_service",
    testonly = True,
    backends = [
        "cpp",
        "ndk",
        "rust",
    ],
    base = "aidl",
    hash_files = ["aidl/.hash"],
    interfaces = [":aidl/example/pkg/IMyService.aidl"],
    parcelables = ["aidl/example/pkg/MyData.aidl"],
    rust_crate_name = "my_service_rs",
    stability = "vintf",
    version = "2",
    visibility = ["//src/example:__subpackages__"],
    deps = ["//src/other:base_aidl"],
)
`,
			wantGN: `aidl("my_service") {
	testonly = true
	backends = [
		"cpp",
		"ndk",
		"rust",
	]
	base = "aidl"
	interfaces = [
		"aidl/example/pkg/IMyService.aidl",
	]
	parcelables = [
		"aidl/example/pkg/MyData.aidl",
	]
	rust_crate_name = "my_service_rs"
	stability = "vintf"
	version = "2"
	visibility = [
		":*",
		"//src/example/*",
	]
	deps = [
		"//src/other:base_aidl",
	]
}`,
		},
		{
			name: "aidl_cpp with bases, is_bootstrap, and structured = False",
			bazel: `load("//build/bazel/rules/aidl:aidl.bzl", "aidl_cpp")

aidl_cpp(
    name = "my_cpp_lib",
    bases = [
        "//other/pkg/aidl",
        "aidl",
    ],
    interfaces = ["//other/pkg:aidl/other/IFoo.aidl"],
    is_bootstrap = True,
    structured = False,
)
`,
			wantGN: `aidl_cpp("my_cpp_lib") {
	bases = [
		"//other/pkg/aidl",
		"aidl",
	]
	interfaces = [
		"//other/pkg/aidl/other/IFoo.aidl",
	]
	is_bootstrap = true
	structured = false
}`,
		},
		{
			name: "aidl_ndk with bases and deps",
			bazel: `load("//build/bazel/rules/aidl:aidl.bzl", "aidl_ndk")

aidl_ndk(
    name = "my_ndk_lib",
    bases = [
        "aidl",
        "//third_party/aidl/shared",
    ],
    hash_files = ["aidl/.hash"],
    parcelables = ["aidl/example/Data.aidl"],
    stability = "vintf",
    version = "1",
    deps = [":base_ndk"],
)
`,
			wantGN: `aidl_ndk("my_ndk_lib") {
	bases = [
		"aidl",
		"//third_party/aidl/shared",
	]
	parcelables = [
		"aidl/example/Data.aidl",
	]
	stability = "vintf"
	version = "1"
	deps = [
		":base_ndk",
	]
}`,
		},
		{
			name: "aidl_rust with explicit rust_crate_name, include_bases, include_files, and extra_rust_deps",
			bazel: `load("//build/bazel/rules/aidl:aidl.bzl", "aidl_rust")

aidl_rust(
    name = "my_rust_lib",
    base = "aidl",
    extra_rust_deps = [
        "//src/starnix/lib/custom_surface",
        "//third_party/rust_crates/vendor:anyhow",
    ],
    include_bases = ["extra_aidl"],
    include_files = ["extra_aidl/android/view/Surface.aidl"],
    interfaces = ["aidl/example/IMyService.aidl"],
    rust_crate_name = "my_rust_crate",
    deps = [":base_rust"],
)
`,
			wantGN: `aidl_rust("my_rust_lib") {
	base = "aidl"
	extra_rust_deps = [
		"//src/starnix/lib/custom_surface",
		"//third_party/rust_crates:anyhow",
	]
	include_bases = [
		"extra_aidl",
	]
	interfaces = [
		"aidl/example/IMyService.aidl",
	]
	rust_crate_name = "my_rust_crate"
	deps = [
		":base_rust",
	]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestUnsupportedTestAttributes(t *testing.T) {
	for _, tc := range []struct {
		name  string
		bazel string
	}{
		{
			name: "host_go_test with data",
			bazel: `host_go_test(
	name = "foo_test",
	srcs = ["foo_test.go"],
	data = [":testdata"],
)`,
		},
		{
			// GN python_binary() doesn't support `imports`.
			name: "py_binary with imports",
			bazel: `py_binary(
	name = "bin",
	srcs = ["main.py"],
	imports = ["."],
	main = "main.py",
)`,
		},
		{
			name: "fx_unittest_package with non-literal unit tests",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin", BAR_TEST],
)`,
		},
		{
			name: "fx_unittest_package with environments",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	environments = ["//build/testing/environments:emu_env"],
)`,
		},
		{
			name: "fx_unittest_package with negative parallel",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	parallel = -1,
)`,
		},
		{
			name: "fx_unittest_package with non-integer parallel",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	parallel = "4",
)`,
		},
		{
			name: "fx_unittest_package with negative package_resolution_timeout_secs",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	package_resolution_timeout_secs = -1,
)`,
		},
		{
			name: "fx_unittest_package with non-integer package_resolution_timeout_secs",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	package_resolution_timeout_secs = "660",
)`,
		},
		{
			name: "fx_unittest_package with non-boolean create_no_exception_channel",
			bazel: `fx_unittest_package(
	name = "foo-test",
	unit_tests = [":foo_bin"],
	create_no_exception_channel = "yes",
)`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			if _, err := bazelToGN(f); err == nil {
				t.Errorf("Unexpected success converting Bazel targets. Bazel source:\n%s", tc.bazel)
			}
		})
	}
}

func TestSkipAnnotationError(t *testing.T) {
	for _, tc := range []struct {
		name  string
		bazel string
	}{
		{
			name: "skip annotation not immediately before target",
			bazel: `
# @bazel2gn:skip
# Some other comment
go_library(
    name = "foo",
)
`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			_, err := bazelToGN(f)
			if err == nil {
				t.Errorf("Unexpected success converting Bazel targets. Bazel source:\n%s", tc.bazel)
			}
		})
	}
}

func TestSkipAnnotation(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "Skip attributes",
			bazel: `
go_library(
    name = "foo",
    srcs = ["foo.cc"],
    # @bazel2gn:skip
    pure = "off",
    deps = ["//foo/bar"],
    cgo = "skipped",  # @bazel2gn:skip
)
`,
			wantGN: `go_library("foo") {
	sources = [
		"foo.cc",
	]
	deps = [
		"//foo/bar",
	]
}`,
		},
		{
			name: "Skip annotations",
			bazel: `
# @bazel2gn:skip
go_library(
    name = "foo",
)

# @bazel2gn:skip

go_library(
    name = "bar",
)

# Some other comment
# @bazel2gn:skip
go_library(
    name = "baz",
)
`,
			wantGN: ``,
		},
		{
			name: "NOT skip annotations",
			bazel: `
# @bazel2gn:skip-please
go_library(
    name = "qux",
)
`,
			wantGN: `go_library("qux") {
}`,
		},
		{
			name: "Multiple targets mixed",
			bazel: `
go_library(
    name = "foo",
)

# @bazel2gn:skip
go_test(
    name = "bar",
)

go_binary(
    name = "baz",
)
`,
			wantGN: `go_library("foo") {
}
go_binary("baz") {
}`,
		},
		{
			name: "Skip list member with comment above",
			bazel: `
cc_library(
	name = "foo",
	copt = [
		# @bazel2gn:skip
		"-ffuchsia-api-level=4293918720",
		"-Wno-vla-cxx-extension",
	],
)
`,
			wantGN: `static_library("foo") {
	copt = [
		"-Wno-vla-cxx-extension",
	]
}`,
		},
		{
			name: "Skip list member with comment inline",
			bazel: `
cc_library(
	name = "foo",
	copt = [
		# The API level number below is meant to stand out and look somewhat like "SKIPPED".
		"-ffuchsia-api-level=5718830",  # @bazel2gn:skip
		"-Wno-vla-cxx-extension",
	],
)
`,
			wantGN: `static_library("foo") {
	copt = [
		"-Wno-vla-cxx-extension",
	]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestPathOverwriteAnnotations(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			// Some instances of `path_overwrite` are ignored because it is only handled for
			// specific attributes. Specifically, `copts` and `visibility` list items are not overwritten.
			// TODO(https://fxbug.dev/543568916): This should fail or overwrite all of the list elements.
			// If it is made to fail, break out the test of the supported attributes into a passing
			// test and break out all the unsupported attributes into separate failing tests.
			name: "unexpected success converting: path_overwrite on cc attribute list items",
			bazel: `cc_library(
	name = "foo",
	srcs = [
		"path/to/bar.cc",
		"path/to/bar.h",  # @bazel2gn:path_overwrite:path/to/overwritten_internal.h
		"path/to/baz.cc",
		"path/to/skipped.cc",  # @bazel2gn:skip
		"yet/another/path/to/foo.cc",
	],
	hdrs = [
		"path/to/baz.h",  # @bazel2gn:path_overwrite:path/overwritten.h
		"path/to/foo.h",
	],  # @bazel2gn:skip
	deps = [
		"//path/to:foo",
		"//yet/another/path/to:bar",  # @bazel2gn:path_overwrite://yet/another/path/to:overwritten
	],
	# The overwrite value demonstrates that quotes are added even when the path is already quoted
	# but results in invalid GN.
	implementation_deps = [
		"//path/to:bar",  # @bazel2gn:path_overwrite:"//path/to_gn_lib:bar"
	],
	copts = [
		"-Wno-implicit-fallthrough",  # @bazel2gn:path_overwrite://build/config:ignored
	],
	visibility = [
		":__pkg__",  # @bazel2gn:path_overwrite://path/to/ignored/*
		"//path/to/dir:__subpackages__",
	],
)
`,
			wantGN: `static_library("foo") {
	sources = [
		"path/to/bar.cc",
		"path/to/overwritten_internal.h",
		"path/to/baz.cc",
		"yet/another/path/to/foo.cc",
	]
	public_deps = [
		"//path/to:foo",
		"//yet/another/path/to:overwritten",
	]
	deps = [
		""//path/to_gn_lib:bar"",
	]
	configs += [
		"//build/config:Wno-implicit-fallthrough",
	]
	visibility = [
		":*",
		"//path/to/dir/*",
	]
}`,
		},
		{
			// `path_overwrite` is ignored because `attrAssignmentToGN()` does not check for
			// `path_overwrite` annotations on the right hand side.
			// TODO(https://fxbug.dev/543568916): This should fail.
			name: "unexpected success converting: path_overwrite on cc attributes",
			bazel: `cc_library(
	name = "foo",  # @bazel2gn:path_overwrite:ignored_name
	# The overwrite value would demonstrate whether escape characters are converted.
	srcs = [
		"path/to/bar.cc",
		"path/to/bar.h",
		"path/to/baz.cc",
		"path/to/skipped.cc",  # @bazel2gn:skip
		"yet/another/path/to/foo.cc",
	],  # @bazel2gn:path_overwrite:[\n  "path/to/overwritten_bar.cc",\n  "path/to/overwritten_baz.cc"\n]
	hdrs = [
		"path/to/baz.h",  # @bazel2gn:path_overwrite:should_be_ignored.h
		"path/to/foo.h",
	],  # @bazel2gn:path_overwrite:[ "path/to/overwritten.h" ]
	deps = [
		"//path/to:foo",
		"//yet/another/path/to:bar",
	],  # @bazel2gn:path_overwrite:[ "//yet/another/path/to:overwritten" ]
	implementation_deps = [
		"//path/to:bar",
	],  # @bazel2gn:path_overwrite:[ "//path/to_gn_lib:bar" ]
	copts = [
		"-Wno-implicit-fallthrough",
	],  # @bazel2gn:path_overwrite:[ "//build/config:ignored" ]
	visibility = [
		":__pkg__",
		"//path/to/dir:__subpackages__",
	],  # @bazel2gn:path_overwrite:[ "//path/to/ignored/*" ]
)
`,
			wantGN: `static_library("foo") {
	sources = [
		"path/to/bar.cc",
		"path/to/bar.h",
		"path/to/baz.cc",
		"yet/another/path/to/foo.cc",
	]
	public = [
		"path/to/baz.h",
		"path/to/foo.h",
	]
	public_deps = [
		"//path/to:foo",
		"//yet/another/path/to:bar",
	]
	deps = [
		"//path/to:bar",
	]
	configs += [
		"//build/config:Wno-implicit-fallthrough",
	]
	visibility = [
		":*",
		"//path/to/dir/*",
	]
}`,
		},
		{
			// `path_overwrite` is ignored because `assignStmtToGN()`, which handles file-level variable
			// assignments, converts `stmt.LHS` and `stmt.RHS` separately and does not check for
			// `path_overwrite` annotations on the statement level.
			// TODO(https://fxbug.dev/543568916): This should fail or generate
			// `zbi_source_file = "overwritten.fidl"`.
			name: "unexpected success converting: path_overwrite on file-level variable assignment",
			bazel: `zbi_source_file = "board.fidl"  # @bazel2gn:path_overwrite:overwritten.fidl

fidl_library(
	name = "zbi",
	srcs = [zbi_source_file],
)
`,
			wantGN: `zbi_source_file = "board.fidl"

# To avoid "Assignment had no effect" from GN.
# It's possible this variable is only used in if conditions (e.g. is_host).
not_needed([ "zbi_source_file" ])

fidl("zbi") {
	sources = [
		zbi_source_file,
	]
}`,
		},
		{
			// `path_overwrite` is ignored because `rustenvToGN()`, which handles the `rustc_env`
			// attribute, only converts keys and values and does not check for `path_overwrite`
			// annotations on dictionary entries.
			// TODO(https://fxbug.dev/543568916): This should fail.
			name: "unexpected success converting: path_overwrite on rustc_env dictionary entry",
			bazel: `rustc_library(
	name = "lib",
	rustc_env = {
		"FOO": "bar",  # @bazel2gn:path_overwrite:FOO=overwritten
	}
)
`,
			wantGN: `rustc_library("lib") {
	rustenv = [
		"FOO=bar",
	]
}`,
		},
		{
			// `path_overwrite` is ignored because target name extraction only converts `binaryExpr.Y`
			// (the RHS literal) and does not check for `path_overwrite` annotations on the
			// `name = "..."` assignment statement.
			// TODO(https://fxbug.dev/543568916): This should fail.
			name: "unexpected success converting: path_overwrite on name attribute",
			bazel: `go_library(
	name = "test",  # @bazel2gn:path_overwrite:overwritten_name
)
`,
			wantGN: `go_library("test") {
}`,
		},
		{
			name: "path_overwrite inside select() statement - on list item",
			bazel: `go_library(
	name = "test",
	deps = select({
		"@platforms//os:fuchsia": [
			"//src:foo"  # @bazel2gn:path_overwrite://src/overwritten/fuchsia
		],
		"//conditions:default": [
			"//src:host",  # @bazel2gn:path_overwrite://src/overwritten/host
		],
	}),
)
`,
			wantGN: `go_library("test") {
	if (is_fuchsia) {
		deps = [
			"//src/overwritten/fuchsia",
		]
	} else {
		deps = [
			"//src/overwritten/host",
		]
	}
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

// Tests use of `raw_overwrite` annotations.
// See `TestVisibilityConversion` for tests of `raw_overwrite` use in and on `visibility`.
func TestRawOverwriteAnnotations(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			// Except for `visibility`, `raw_overwrite` is ignored because `bazelFilePathsToGN()` and
			// `bazelDepToGN()` only handle `path_overwrite`, and some attribute lists are not checked
			// for annotations at all.
			// TODO(https://fxbug.dev/543568916): This should fail or overwrite all of the list elements.
			// If it is made to fail, break out the test of the supported attributes into a passing
			// test and break out all the unsupported attributes into separate failing tests.
			name: "unexpected success converting: raw_overwrite on cc attribute list items",
			bazel: `cc_library(
	name = "foo",
	srcs = [
		"path/to/bar.cc",
		"path/to/bar.h",  # @bazel2gn:raw_overwrite:"path/to/ignored.h"
		"path/to/baz.cc",
		"path/to/skipped.cc",  # @bazel2gn:skip
		"yet/another/path/to/foo.cc",
	],
	hdrs = [
		"path/to/baz.h",  # @bazel2gn:raw_overwrite:"path/ignored.h"
		"path/to/foo.h",
	],  # @bazel2gn:skip
	deps = [
		"//path/to:foo",
		"//yet/another/path/to:bar",  # @bazel2gn:raw_overwrite:"//yet/another/path/to:ignored"
	],
	implementation_deps = [
		"//path/to:bar",  # @bazel2gn:raw_overwrite:"//path/to/ignored:bar"
	],
	copts = [
		"-Wno-implicit-fallthrough",  # @bazel2gn:raw_overwrite://build/config:ignored
	],
	visibility = [
		":__pkg__",  # @bazel2gn:raw_overwrite:"./*"
		"//path/to/dir:__subpackages__",
	],
)
`,
			wantGN: `static_library("foo") {
	sources = [
		"path/to/bar.cc",
		"path/to/bar.h",
		"path/to/baz.cc",
		"yet/another/path/to/foo.cc",
	]
	public_deps = [
		"//path/to:foo",
		"//yet/another/path/to:bar",
	]
	deps = [
		"//path/to:bar",
	]
	configs += [
		"//build/config:Wno-implicit-fallthrough",
	]
	visibility = [
		"./*",
		"//path/to/dir/*",
	]
}`},
		{
			// `raw_overwrite` is ignored because `attrAssignmentToGN()` does not check for
			// `raw_overwrite` annotations on the right hand side.
			// TODO(https://fxbug.dev/543568916): This should fail or overwrite the list elements.
			name: "unexpected success converting: raw_overwrite on cc attributes",
			bazel: `cc_library(
	name = "foo",  # @bazel2gn:path_overwrite:ignored_name
	# The overwrite value demonstrates that escape characters are not converted but results
	# in invalid GN because these characters are present in the converted target.
	srcs = [
		"path/to/bar.cc",
		"path/to/bar.h",
		"path/to/baz.cc",
		"path/to/skipped.cc",  # @bazel2gn:skip
		"yet/another/path/to/foo.cc",
	],  # @bazel2gn:raw_overwrite:[\n  "path/to/overwritten_bar.cc",\n  "path/to/overwritten_baz.cc"\n]
	hdrs = [
		"path/to/baz.h",  # @bazel2gn:raw_overwrite:"should_be_ignored.h"
		"path/to/foo.h",
	],  # @bazel2gn:raw_overwrite:[ "path/to/overwritten.h" ]
	deps = [
		"//path/to:foo",
		"//yet/another/path/to:bar",
	],  # @bazel2gn:raw_overwrite:[ "//yet/another/path/to:overwritten" ]
	implementation_deps = [
		"//path/to:bar",
	],  # @bazel2gn:raw_overwrite:[ "//path/to_gn_lib:bar" ]
	copts = [
		"-Wno-implicit-fallthrough",
	],  # @bazel2gn:raw_overwrite:[]
	visibility = [
		":__pkg__",
		"//path/to/dir:__subpackages__",
	],  # @bazel2gn:raw_overwrite:[ "*" ]
)
`,
			wantGN: `static_library("foo") {
	sources = [\n  "path/to/overwritten_bar.cc",\n  "path/to/overwritten_baz.cc"\n]
	public = [ "path/to/overwritten.h" ]
	public_deps = [ "//yet/another/path/to:overwritten" ]
	deps = [ "//path/to_gn_lib:bar" ]
	configs += []
	visibility = [ "*" ]
}`,
		},
		{
			// `raw_overwrite` is ignored because `assignStmtToGN()`, which handles file-level variable
			// assignments, converts `stmt.LHS` and `stmt.RHS` separately and does not check for
			// `raw_overwrite` annotations on the statement level.
			// TODO(https://fxbug.dev/543568916): This should fail or generate
			// `zbi_sources = [ "overwritten.fidl" ]`.
			name: "unexpected success converting: raw_overwrite on file-level variable assignment",
			bazel: `zbi_sources = [
	"board.fidl",
]  # @bazel2gn:raw_overwrite:[ "overwritten.fidl" ]

fidl_library(
	name = "zbi",
	srcs = zbi_sources,
)
`,
			wantGN: `zbi_sources = [
	"board.fidl",
]

# To avoid "Assignment had no effect" from GN.
# It's possible this variable is only used in if conditions (e.g. is_host).
not_needed([ "zbi_sources" ])

fidl("zbi") {
	sources = zbi_sources
}`,
		},
		{
			name: "raw_overwrite on entire rustc_env dictionary attribute",
			bazel: `rustc_library(
	name = "lib",
	rustc_env = {
		"FOO": "bar",
	},  # @bazel2gn:raw_overwrite:[ "FOO=overwritten" ]
)
`,
			wantGN: `rustc_library("lib") {
	rustenv = [ "FOO=overwritten" ]
}`,
		},
		{
			// `raw_overwrite` is ignored because `rustenvToGN()`, which handles the `rustc_env`
			// attribute, only converts keys and values and does not check for `raw_overwrite`
			// annotations on dictionary entries.
			// TODO(https://fxbug.dev/543568916): This should fail or generate
			// `rustenv = [ "FOO=overwritten" ]`.
			name: "unexpected success converting: raw_overwrite on rustc_env dictionary entry",
			bazel: `rustc_library(
	name = "lib",
	rustc_env = {
		"FOO": "bar",  # @bazel2gn:raw_overwrite:"FOO=overwritten"
	}
)
`,
			wantGN: `rustc_library("lib") {
	rustenv = [
		"FOO=bar",
	]
}`,
		},
		{
			// `raw_overwrite` is ignored because target name extraction only converts `binaryExpr.Y`
			// (the RHS literal) and does not check for `raw_overwrite` annotations on the
			// `name = "..."` assignment statement.
			// TODO(https://fxbug.dev/543568916): This should fail or generate
			// `go_library("overwritten_name") { }`.
			name: "unexpected success converting: raw_overwrite on name attribute",
			bazel: `go_library(
	name = "test",  # @bazel2gn:raw_overwrite:"overwritten_name"
)
`,
			wantGN: `go_library("test") {
}`,
		},
		{
			// `raw_overwrite` is ignored because `StmtToGN()`, which converts top-level statements, only
			// checks for `skip` annotations and does not check for `raw_overwrite` annotations.
			// TODO(https://fxbug.dev/543568916): This should fail or generate
			// `group("test_group") { deps = [ ":bar"] }`.
			name: "unexpected success converting: raw_overwrite on target statement",
			bazel: `go_library(
	name = "test",
) # @bazel2gn:raw_overwrite:group("test_group") { deps = [ ":bar"] }
`,
			wantGN: `go_library("test") {
}`,
		},
		{
			name: "raw_overwrite at the end of select() statement",
			bazel: `go_library(
	name = "test",
	deps = select({
		"@platforms//os:fuchsia": [ "//src:foo" ],
		"//conditions:default": [],
	}),  # @bazel2gn:raw_overwrite:[ "//src:overwritten" ]
)
`,
			wantGN: `go_library("test") {
	deps = [ "//src:overwritten" ]
}`,
		},
		{
			// TODO(https://fxbug.dev/543568916): This should fail or overwrite the list elements.
			name: "raw_overwrite inside select() statement - on list item",
			bazel: `go_library(
	name = "test",
	deps = select({
		"@platforms//os:fuchsia": [
			"//src:foo"  # @bazel2gn:raw_overwrite:"//src/overwritten/fuchsia"
		],
		"//conditions:default": [
			"//src:host",  # @bazel2gn:raw_overwrite:"//src/overwritten/host"
		],
	}),
)
`,
			wantGN: `go_library("test") {
	if (is_fuchsia) {
		deps = [
			"//src:foo",
		]
	} else {
		deps = [
			"//src:host",
		]
	}
}`,
		},
		{
			// TODO(https://fxbug.dev/543568916): This should fail or overwrite the list.
			name: "raw_overwrite inside select() statement - on condition value",
			bazel: `go_library(
	name = "test",
	deps = select({
		"@platforms//os:fuchsia": [
			"//src:foo"
		],  # @bazel2gn:raw_overwrite:[ "//src/overwritten/fuchsia" ]
		"//conditions:default": [
			"//src:host",
		],  # @bazel2gn:raw_overwrite:[ "//src/overwritten/host" ]
	}),
)
`,
			wantGN: `go_library("test") {
	if (is_fuchsia) {
		deps = [
			"//src:foo",
		]
	} else {
		deps = [
			"//src:host",
		]
	}
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

// Tests valid annotation scenarios not covered by other tests.
func TestAnnotations(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "skipped attribute ignores unknown annotation on list item",
			bazel: `go_library(
	name = "test",
	visibility = [
		"//path/to/foo:__pkg__",  # @bazel2gn:unknown_annotation
		"//path/to/bar:__subpackages__",
	],  # @bazel2gn:skip
)`,
			wantGN: `go_library("test") {
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

// Tests invalid annotations that should be caught and fail the conversion. However, they are
// currently ignored or processed in unexpected ways.
// TODO(https://fxbug.dev/543568916): Make conversion fail in these cases and change the tests to
// expect errors.
func TestInvalidAnnotations(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			// The skip annotation is ignored in all cases. When `raw_overwrite` comes first, the
			// generated output includes the skip annotation. When that skip annotation does not begin
			// with a second `#`, the generated GN is invalid.
			// TODO(https://fxbug.dev/543568916): This should fail.
			name: "unexpected success converting: multiple annotations on the same list item line",
			bazel: `go_library(
	name = "test",
	visibility = [
		"//path/to/foo:__pkg__",  # @bazel2gn:raw_overwrite:"//foo/*" # @bazel2gn:skip
		"//path/to/bar:bar",  # @bazel2gn:skip # @bazel2gn:raw_overwrite:"//bar/*"
		"//path/to/foo2:__pkg__",  # @bazel2gn:raw_overwrite:"//foo2:*" @bazel2gn:skip
		"//path/to/bar2:bar2",  # @bazel2gn:skip @bazel2gn:raw_overwrite:"//bar2:*"
		"//redundant/path/in/gn:__pkg__",
	],
)`,
			wantGN: `go_library("test") {
	visibility = [
		":*",
		"//foo/*" # @bazel2gn:skip,
		"//path/to/bar:bar",
		"//foo2:*" @bazel2gn:skip,
		"//path/to/bar2:bar2",
		"//redundant/path/in/gn:*",
	]
}`,
		},
		{
			// The skip annotation is ignored in all cases. When `raw_overwrite` comes first, the
			// generated output includes the skip annotation. When that skip annotation does not begin
			// with a second `#`, the generated GN is invalid.
			// TODO(https://fxbug.dev/543568916): This should fail.
			name: "unexpected success converting: multiple annotations on the same attribute",
			bazel: `cc_library(
	name = "test",
	srcs = [
		"bazel.cc",
	],  # @bazel2gn:raw_overwrite:[ "gn.cc" ] @bazel2gn:skip
	hdrs = [
		"bazel.h",
	],  # @bazel2gn:raw_overwrite:[ "gn.h" ] # @bazel2gn:skip
	visibility = [
		"//path/to/foo2:__pkg__",
	],  # @bazel2gn:skip @bazel2gn:raw_overwrite:[ "//gn/path:*" ]
)`,
			wantGN: `static_library("test") {
	sources = [ "gn.cc" ] @bazel2gn:skip
	public = [ "gn.h" ] # @bazel2gn:skip
	visibility = [
		":*",
		"//path/to/foo2:*",
	]
}`,
		},
		{
			// Only the `raw_overwrite` annotation is processed. Because the clear annotation does not
			// begin with a second `#`, the generated GN is invalid.
			// TODO(https://fxbug.dev/543568916): This should fail.
			name: "unexpected success converting: raw_overwrite and configs clearing annotations",
			bazel: `cc_library(
	name = "test",
	copts = [
		"-Wno-implicit-fallthrough",
	],  # @bazel2gn:raw_overwrite:[ "//build/config:overwritten" ] @bazel2gn:clear
)
`,
			wantGN: `static_library("test") {
	configs += [ "//build/config:overwritten" ] @bazel2gn:clear
}`,
		},
		{
			// Neither the `clear` nor `raw_overwrite` annotations are processed.
			// TODO(https://fxbug.dev/543568916): This should fail.
			name: "unexpected success converting: config clearing and raw_overwrite annotations",
			bazel: `cc_library(
	name = "test",
	copts = [
		"-Wno-implicit-fallthrough",
	],  # @bazel2gn:clear @bazel2gn:raw_overwrite:[ "//build/config:overwritten" ]
)
`,
			wantGN: `static_library("test") {
	configs += [
		"//build/config:Wno-implicit-fallthrough",
	]
}`,
		},
		{
			// TODO(https://fxbug.dev/543568916): This should fail because `path_overwrite` is not
			// supported for `visibility`.
			name: "unexpected success converting: unknown annotation on list item",
			bazel: `go_library(
	name = "test",
	visibility = [
		"//path/to/foo:__pkg__",  # @bazel2gn:path_overwrite:"//*"
		"//path/to/bar:skipped",  # @bazel2gn:skip
		"//redundant/path/in/gn:__pkg__",
	],
)`,
			wantGN: `go_library("test") {
	visibility = [
		":*",
		"//path/to/foo:*",
		"//redundant/path/in/gn:*",
	]
}`,
		},
		{
			// TODO(https://fxbug.dev/543568916): This should fail.
			name: "unexpected success converting: unknown annotation on list item",
			bazel: `go_library(
	name = "test",
	visibility = [
		"//path/to/foo:__pkg__",  # @bazel2gn:unknown_annotation
		"//path/to/bar:__subpackages__",
	],
)`,
			wantGN: `go_library("test") {
	visibility = [
		":*",
		"//path/to/foo:*",
		"//path/to/bar/*",
	]
}`,
		},
		{
			// TODO(https://fxbug.dev/543568916): This should fail.
			name: "unexpected success converting: unknown annotation on the list",
			bazel: `go_library(
	name = "test",
	visibility = [
		"//path/to/foo:__pkg__",
	],  # @bazel2gn:unknown_annotation
)`,
			wantGN: `go_library("test") {
	visibility = [
		":*",
		"//path/to/foo:*",
	]
}`,
		},
		{
			// TODO(https://fxbug.dev/543568916): This should probably fail.
			name: "unexpected success converting: incorrect bazel2gn prefix",
			bazel: `go_library(
	name = "test",
	visibility = [
		"//path/to/bar:bar",  # @bzl2gn:skip
	],
)`,
			wantGN: `go_library("test") {
	visibility = [
		":*",
		"//path/to/bar:bar",
	]
}`,
		},
		{
			// TODO(https://fxbug.dev/543568916): This should fail.
			name: "unexpected success converting: space instead of colon",
			bazel: `go_library(
	name = "test",
	visibility = [
		"//path/to/baz:*",  # @bazel2gn skip
	],
)`,
			wantGN: `go_library("test") {
	visibility = [
		":*",
		"//path/to/baz:*",
	]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestAspectHintsAndExpectIncludes(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "cml_shard and expect_includes transform .shard labels to .shard.cml paths",
			bazel: `cml_shard(
	name = "client.shard",
	includes = [
		":offer.shard",
		":use.shard",
	],
	shard = "client.shard.cml",
)

expect_includes(
	name = "client_includes",
	includes = [
		":client.shard",
		"//sdk/lib/syslog:use.shard",
		"offer.shard.cml",
	],
	deps = [":base_includes"],
)`,
			wantGN: `expect_includes("client_includes") {
	includes = [
		"client.shard.cml",
		"//sdk/lib/syslog/use.shard.cml",
		"offer.shard.cml",
	]
	deps = [
		":base_includes",
	]
}`,
		},
		{
			name: "expect_includes omits required_package_components",
			bazel: `expect_includes(
	name = "includes",
	includes = [":client.shard"],
	required_package_components = ["//foo:server_component"],
)`,
			wantGN: `expect_includes("includes") {
	includes = [
		"client.shard.cml",
	]
}`,
		},
		{
			name: "driver_bind_bytecode",
			bazel: `load("//build/bazel/rules/bind:driver_bind_bytecode.bzl", "driver_bind_bytecode")
load("//build/bazel/rules/bind:driver_bind_bytecode_test.bzl", "driver_bind_bytecode_test")

driver_bind_bytecode(
	name = "foo_bind",
	src = ":meta/foo.bind",
	bind_output = "foo.bindbc",
	deps = ["//src/devices/bind/fuchsia.test"],
)

driver_bind_bytecode_test(
	name = "foo_bind_test",
	bytecode = ":foo_bind",
	test_specification = ":meta/bind_tests.json",
)

driver_bind_bytecode(
	name = "manual_bind",
	disable_autobind = True,
	visibility = ["//visibility:private"],
)`,
			wantGN: `driver_bind_rules("foo_bind") {
	rules = "meta/foo.bind"
	bind_output = "foo.bindbc"
	deps = [
		"//src/devices/bind/fuchsia.test",
	]
}
driver_bind_rules("manual_bind") {
	disable_autobind = true
	visibility = [
		":*",
	]
}`,
		},
		{
			name: "Fuchsia driver and DML rules",
			bazel: `load("//build/bazel/rules/bind:driver_bind_bytecode.bzl", "driver_bind_bytecode")
load("//build/bazel/rules/drivers:cc_driver.bzl", "cc_driver")
load("//build/bazel/rules/drivers:dml_outputs.bzl", "dml_outputs")
load("//build/bazel/rules/drivers:dml_parser_cc_library.bzl", "dml_parser_cc_library")
load("//build/bazel/rules/drivers:dml_parser_rust_library.bzl", "dml_parser_rust_library")
load("//build/bazel/rules/drivers:driver_component.bzl", "driver_component")
load("//build/bazel/rules/drivers:rust_driver.bzl", "rust_driver")

dml_outputs(
	name = "adc_dml",
	dml = ":meta/adc.dml",
	driver_name = "adc",
)

dml_parser_cc_library(
	name = "adc_dml_parser",
	dml = ":adc_dml",
)

dml_parser_rust_library(
	name = "adc_dml_parser_rust",
	dml = ":adc_dml",
)

driver_bind_bytecode(
	name = "adc_bind",
	bind_output = "adc.bindbc",
	dml = ":adc_dml",
	deps = ["//src/devices/bind/fuchsia"],
)

cc_driver(
	name = "adc_driver",
	output_name = "adc",
	srcs = ["adc.cc"],
	build_flags = ["//build/config:all_source"],
	deps = [
		":adc_dml_parser",
		"//src/devices/lib/driver:driver_runtime",
	],
)

driver_component(
	name = "adc",
	dml = ":adc_dml",
	deps = [
		":adc_bind",
		":adc_driver",
	],
)

rust_driver(
	name = "rust_adc_driver",
	output_name = "rust-adc",
	srcs = ["src/lib.rs"],
	crate_root = "src/lib.rs",
	edition = "2024",
	deps = ["//third_party/rust_crates/vendor:anyhow"],
)

# The default component name is "rust-adc".
driver_component(
	name = "rust_adc",
	manifest = ":meta/rust-adc.cml",
	includes = ["//sdk/lib/syslog:client.shard"],
	deps = [":rust_adc_driver"],
)

driver_component(
	name = "explicit_name",
	component_name = "explicit_name",
	manifest = ":meta/explicit_name.cml",
	deps = [":rust_adc_driver"],
)`,
			wantGN: `fuchsia_driver_dml("adc_dml") {
	dml = "meta/adc.dml"
	driver_name = "adc"
}
fuchsia_driver_dml_cpp_parser("adc_dml_parser") {
	dml_label = ":adc_dml"
}
fuchsia_driver_dml_rust_parser("adc_dml_parser_rust") {
	dml_label = ":adc_dml"
}
driver_bind_rules("adc_bind") {
	bind_output = "adc.bindbc"
	dml_label = ":adc_dml"
	deps = [
		"//src/devices/bind/fuchsia",
	]
}
fuchsia_cc_driver("adc_driver") {
	output_name = "adc"
	sources = [
		"adc.cc",
	]
	configs += [
		"//build/config:all_source",
	]
	deps = [
		":adc_dml_parser",
		"//src/devices/lib/driver:driver_runtime",
	]
}
fuchsia_driver_component("adc") {
	dml_label = ":adc_dml"
	deps = [
		":adc_bind",
		":adc_driver",
	]
}
fuchsia_rust_driver("rust_adc_driver") {
	output_name = "rust-adc"
	sources = [
		"src/lib.rs",
	]
	source_root = "src/lib.rs"
	edition = "2024"
	deps = [
		"//third_party/rust_crates:anyhow",
	]
}
fuchsia_driver_component("rust_adc") {
	component_name = "rust-adc"
	manifest = "meta/rust-adc.cml"
	deps = [
		":rust_adc_driver",
	]
}
fuchsia_driver_component("explicit_name") {
	component_name = "explicit_name"
	manifest = "meta/explicit_name.cml"
	deps = [
		":rust_adc_driver",
	]
}`,
		},
		{
			// TODO(https://fxbug.dev/584335219): Remove once
			// `driver_component(dml = ...)` rejects `component_name`.
			name: "Driver component with DML and redundant component_name",
			bazel: `load("//build/bazel/rules/drivers:dml_outputs.bzl", "dml_outputs")
load("//build/bazel/rules/drivers:driver_component.bzl", "driver_component")

dml_outputs(
	name = "adc-dml",
	dml = ":meta/adc.dml",
	driver_name = "adc",
)

driver_component(
	name = "adc-component",
	component_name = "adc",
	dml = ":adc-dml",
	includes = ["//sdk/lib/syslog:client.shard"],
	deps = [
		":adc_bind",
		":adc_driver",
	],
)`,
			wantGN: `fuchsia_driver_dml("adc-dml") {
	dml = "meta/adc.dml"
	driver_name = "adc"
}
fuchsia_driver_component("adc-component") {
	component_name = "adc"
	dml_label = ":adc-dml"
	deps = [
		":adc_bind",
		":adc_driver",
	]
}`,
		},
		{
			name: "DML outputs with structured config and includes",
			bazel: `load(
	"//build/bazel/rules/components:structured_config.bzl",
	"fuchsia_structured_config_cpp_elf_lib",
	"fuchsia_structured_config_rust_lib",
)
load("//build/bazel/rules/drivers:dml_outputs.bzl", "dml_outputs")

dml_outputs(
	name = "platform_bus_dml",
	component_name = "platform-bus",
	disable_autobind = True,
	dml = ":meta/platform-bus.dml",
	driver_name = "platform-bus",
	includes = ["//sdk/lib/driver_component:power_managed_dispatchers.shard"],
)

fuchsia_structured_config_rust_lib(
	name = "platform_bus_rust_config",
	cm_label = ":platform_bus_dml_manifest",
)

fuchsia_structured_config_cpp_elf_lib(
	name = "platform_bus_config",
	cm_label = ":platform_bus_dml_manifest",
)`,
			wantGN: `fuchsia_driver_dml("platform_bus_dml") {
	component_name = "platform-bus"
	disable_autobind = true
	dml = "meta/platform-bus.dml"
	driver_name = "platform-bus"
}
fuchsia_structured_config_rust_lib("platform_bus_rust_config") {
	cm_label = ":platform_bus_dml_manifest"
}
fuchsia_structured_config_cpp_elf_lib("platform_bus_config") {
	cm_label = ":platform_bus_dml_manifest"
}`,
		},
		{
			name: "Quarantined legacy DFv1 driver rules",
			bazel: `load(
	"//build/bazel/rules/drivers:deprecated_legacy_dfv1.bzl",
	"deprecated_do_not_use_legacy_dfv1_cc_driver",
	"deprecated_do_not_use_legacy_dfv1_driver_component",
)

deprecated_do_not_use_legacy_dfv1_cc_driver(
	name = "integration_test_driver",
	testonly = True,
	srcs = ["test.cc"],
	build_flags = ["//build/config:all_source"],
	output_name = "integration-test",
	deps = [
		"//src/devices/lib/driver",
		"//src/lib/ddk",
		"//src/lib/ddktl",
	],
)

deprecated_do_not_use_legacy_dfv1_driver_component(
	name = "integration-test",
	testonly = True,
	includes = ["//sdk/lib/syslog:client.shard"],
	manifest = "meta/integration-test.cml",
	deps = [
		":integration_test_driver",
		":test_bus_bind",
	],
)`,
			wantGN: `fuchsia_cc_driver("integration_test_driver") {
	testonly = true
	sources = [
		"test.cc",
	]
	configs += [
		"//build/config:all_source",
	]
	output_name = "integration-test"
	deps = [
		"//src/devices/lib/driver",
		"//src/lib/ddk",
		"//src/lib/ddktl",
	]
	legacy = true
}
fuchsia_driver_component("integration-test") {
	testonly = true
	manifest = "meta/integration-test.cml"
	deps = [
		":integration_test_driver",
		":test_bus_bind",
	]
}`,
		},
		{
			name: "aspect_hints as only attribute mapping to deps",
			bazel: `fx_cc_library(
	name = "foo",
	srcs = ["foo.cc"],
	aspect_hints = ["//sdk/lib/syslog:client_includes"],
	deps = ["//zircon/system/ulib/zx"],
)`,
			wantGN: `static_library("foo") {
	sources = [
		"foo.cc",
	]
	deps = [
		"//sdk/lib/syslog:client_includes",
	]
	public_deps = [
		"//zircon/system/ulib/zx",
	]
}`,
		},
		{
			name: "aspect_hints combined with implementation_deps on fx_cc_library",
			bazel: `fx_cc_library(
	name = "foo",
	srcs = ["foo.cc"],
	aspect_hints = ["//sdk/lib/syslog:client_includes"],
	implementation_deps = ["//sdk/lib/fdio"],
	deps = ["//zircon/system/ulib/zx"],
)`,
			wantGN: `static_library("foo") {
	sources = [
		"foo.cc",
	]
	deps = [
		"//sdk/lib/fdio",
	]
	deps += [
		"//sdk/lib/syslog:client_includes",
	]
	public_deps = [
		"//zircon/system/ulib/zx",
	]
}`,
		},
		{
			name: "aspect_hints combined with deps on rustc_library",
			bazel: `rustc_library(
	name = "foo",
	srcs = ["src/lib.rs"],
	aspect_hints = select({
		"@platforms//os:fuchsia": ["//sdk/lib/syslog:client_includes"],
		"//conditions:default": [],
	}),
	deps = ["//third_party/rust_crates/vendor:anyhow"],
)`,
			wantGN: `rustc_library("foo") {
	sources = [
		"src/lib.rs",
	]
	deps = [
		"//third_party/rust_crates:anyhow",
	]
	if (is_fuchsia) {
		deps += [
			"//sdk/lib/syslog:client_includes",
		]
	}
}`,
		},
		{
			name: "aspect_hints combined with conditional fuchsia_implementation_deps",
			bazel: `idk_cc_source_library(
	name = "foo",
	aspect_hints = ["//sdk/lib/syslog:client_includes"],
	fuchsia_implementation_deps = [
		"//zircon/system/ulib/zx_impl",
	],
)`,
			wantGN: `sdk_source_set("foo") {
	deps = []
	if (is_fuchsia) {
		deps += [
			"//zircon/system/ulib/zx_impl",
		]
	}
	deps += [
		"//sdk/lib/syslog:client_includes",
	]
}`,
		},
		{
			name: "aspect_hints combined with select deps without default",
			bazel: `rustc_library(
	name = "foo",
	srcs = ["src/lib.rs"],
	aspect_hints = ["//sdk/lib/syslog:client_includes"],
	deps = select({
		"@platforms//os:fuchsia": ["//third_party/rust_crates/vendor:anyhow"],
	}),
)`,
			wantGN: `rustc_library("foo") {
	deps = []
	sources = [
		"src/lib.rs",
	]
	if (is_fuchsia) {
		deps = [
			"//third_party/rust_crates:anyhow",
		]
	}
	deps += [
		"//sdk/lib/syslog:client_includes",
	]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestRawAttributeAnnotations(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "single raw_attribute on target",
			bazel: `# @bazel2gn:raw_attribute:output_name = "far"
cc_binary(
	name = "bin",
	srcs = ["main.cc"],
)`,
			wantGN: `executable("bin") {
	sources = [
		"main.cc",
	]
	output_name = "far"
}`,
		},
		{
			name: "raw_attribute replaces default enable_mypy on py_library",
			bazel: `# @bazel2gn:raw_attribute:enable_mypy = true
py_library(
	name = "lib",
	srcs = ["lib.py"],
)`,
			wantGN: `python_library("lib") {
	sources = [
		"lib.py",
	]
	enable_mypy = true
}`,
		},
		{
			name: "raw_attribute replaces default enable_mypy on py_binary",
			bazel: `# @bazel2gn:raw_attribute:enable_mypy=true
py_binary(
	name = "bin",
	srcs = ["main.py"],
	main = "main.py",
)`,
			wantGN: `python_binary("bin") {
	sources = [
		"main.py",
	]
	main_source = "main.py"
	enable_mypy=true
}`,
		},
		{
			name: "unrelated raw_attribute keeps default enable_mypy",
			bazel: `# @bazel2gn:raw_attribute:testonly = true
py_library(
	name = "lib",
	srcs = ["lib.py"],
)`,
			wantGN: `python_library("lib") {
	sources = [
		"lib.py",
	]
	enable_mypy = false
	testonly = true
}`,
		},
		{
			// `+=` modifies the default instead of replacing it, so the default
			// must still come first.
			name: "augmented raw_attribute keeps default enable_mypy",
			bazel: `# @bazel2gn:raw_attribute:enable_mypy += true
py_library(
	name = "lib",
	srcs = ["lib.py"],
)`,
			wantGN: `python_library("lib") {
	sources = [
		"lib.py",
	]
	enable_mypy = false
	enable_mypy += true
}`,
		},
		{
			name: "multiple raw_attribute annotations with preceding comment",
			bazel: `# Regular comment explaining why raw attributes are needed.
# @bazel2gn:raw_attribute:script = "kgsl_strings.rs.py"
# @bazel2gn:raw_attribute:args = [ rebase_path("in.rs", root_build_dir) ]
genrule(
	name = "gen_strings",
	srcs = ["in.rs"],
	outs = ["out.rs"],
	cmd = "python3 $(location :kgsl_strings.rs.py) $< $@",  # @bazel2gn:skip
)`,
			wantGN: `action("gen_strings") {
	sources = [
		"in.rs",
	]
	outputs = [
		"out.rs",
	]
	script = "kgsl_strings.rs.py"
	args = [ rebase_path("in.rs", root_build_dir) ]
}`,
		},
		{
			name: "raw_attribute with target_compatible_with",
			bazel: `load("@platforms//host:constraints.bzl", "HOST_CONSTRAINTS")

# @bazel2gn:raw_attribute:output_name = "host_far"
cc_binary(
	name = "bin",
	srcs = ["main.cc"],
	target_compatible_with = HOST_CONSTRAINTS,
)`,
			wantGN: `if (is_host) {
	executable("bin") {
		sources = [
			"main.cc",
		]
		output_name = "host_far"
	}
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestRawAttributeAnnotationErrors(t *testing.T) {
	for _, tc := range []struct {
		name  string
		bazel string
	}{
		{
			name: "empty raw_attribute",
			bazel: `# @bazel2gn:raw_attribute:
cc_binary(
	name = "bin",
	srcs = ["main.cc"],
)`,
		},
		{
			name: "raw_attribute not immediately above target",
			bazel: `# @bazel2gn:raw_attribute:output_name = "far"
# Unrelated comment between annotation and target.
cc_binary(
	name = "bin",
	srcs = ["main.cc"],
)`,
		},
		{
			name: "raw_attribute on attribute instead of target",
			bazel: `cc_binary(
	name = "bin",
	srcs = ["main.cc"],  # @bazel2gn:raw_attribute:output_name = "far"
)`,
		},
		{
			name: "raw_attribute on variable assignment",
			bazel: `# @bazel2gn:raw_attribute:output_name = "far"
FOO = ["bar"]`,
		},
		{
			name: "raw_attribute at bottom of target body before closing paren",
			bazel: `cc_binary(
	name = "bin1",
	srcs = ["main.cc"],
	# @bazel2gn:raw_attribute:output_name = "foo"
)

cc_binary(
	name = "bin2",
	srcs = ["other.cc"],
)`,
		},
		{
			name: "raw_attribute inside list attribute",
			bazel: `cc_binary(
	name = "bin",
	srcs = [
		# @bazel2gn:raw_attribute:output_name = "far"
		"main.cc",
	],
)`,
		},
		{
			name: "raw_attribute on rustc_check_cfg_build_flags",
			bazel: `# @bazel2gn:raw_attribute:output_name = "foo"
rustc_check_cfg_build_flags(
	name = "check_cfg",
)`,
		},
		{
			name: "raw_attribute on package",
			bazel: `# @bazel2gn:raw_attribute:output_name = "foo"
package(default_applicable_licenses = ["//:license"])`,
		},
		{
			name: "raw_attribute on no-op rule without GN equivalent",
			bazel: `# @bazel2gn:raw_attribute:output_name = "foo"
exports_files(["foo.txt"])`,
		},
		{
			name: "raw_attribute on test_suite",
			bazel: `# @bazel2gn:raw_attribute:data_deps = []
test_suite(
	name = "tests",
	tests = [":foo_test"],
)`,
		},
		{
			name: "empty line between raw_attribute and target",
			bazel: `# @bazel2gn:raw_attribute:output_name = "far"

cc_binary(
	name = "bin",
	srcs = ["main.cc"],
)`,
		},
		{
			name: "fx_cc_test_binary with testonly = False",
			bazel: `fx_cc_test_binary(
	name = "foo_test",
	testonly = False,
	srcs = ["foo_test.cc"],
)`,
		},
		{
			name: "fx_cc_test_binary with raw_attribute emit_tool_path",
			bazel: `# @bazel2gn:raw_attribute:emit_tool_path = true
fx_cc_test_binary(
	name = "foo_test",
	srcs = ["foo_test.cc"],
)`,
		},
		{
			name: "fx_cc_test_binary with non-boolean testonly",
			bazel: `fx_cc_test_binary(
	name = "foo_test",
	testonly = "true",
	srcs = ["foo_test.cc"],
)`,
		},
		{
			name: "fx_cc_binary with both gn_output_name and raw_attribute output_name",
			bazel: `# @bazel2gn:raw_attribute:output_name = "bar"
fx_cc_binary(
	name = "foo",
	srcs = ["main.cc"],
	gn_output_name = "baz",
)`,
		},
		{
			name: "fx_cc_test_binary with non-literal gn_output_name",
			bazel: `fx_cc_test_binary(
	name = "foo_test",
	srcs = ["foo_test.cc"],
	gn_output_name = "foo" + "_test",
)`,
		},
		{
			name: "aidl with unsupported aidl_gen override",
			bazel: `aidl(
	name = "foo_aidl",
	base = "aidl",
	parcelables = ["aidl/Foo.aidl"],
	aidl_gen = ":mock_aidl_gen",
)`,
		},
		{
			name: "aidl_cpp with unsupported runtime_deps override",
			bazel: `aidl_cpp(
	name = "foo_cpp",
	base = "aidl",
	parcelables = ["aidl/Foo.aidl"],
	runtime_deps = [":stub_binder_cc"],
)`,
		},
		{
			name: "aidl_rust with unsupported aidl_rust_glue override",
			bazel: `aidl_rust(
	name = "foo_rust",
	base = "aidl",
	parcelables = ["aidl/Foo.aidl"],
	aidl_rust_glue = ":mock_rust_glue",
)`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			if _, err := bazelToGN(f); err == nil {
				t.Errorf("Unexpected success converting Bazel targets. Bazel source:\n%s", tc.bazel)
			}
		})
	}
}

func TestCmlShardValidation(t *testing.T) {
	for _, tc := range []struct {
		name  string
		bazel string
	}{
		{
			name: "cml_shard name does not end in .shard",
			bazel: `cml_shard(
	name = "client.shard.cml",
	shard = "client.shard.cml",
)`,
		},
		{
			name: "cml_shard missing shard attribute",
			bazel: `cml_shard(
	name = "client.shard",
)`,
		},
		{
			name: "cml_shard shard does not match name + .cml",
			bazel: `cml_shard(
	name = "client.shard",
	shard = "other.shard.cml",
)`,
		},
		{
			name: "expect_includes includes entry does not end in .shard or .cml",
			bazel: `expect_includes(
	name = "client_includes",
	includes = [":invalid_target"],
)`,
		},
		{
			name: "icu_renamed_binary missing binary",
			bazel: `icu_renamed_binary(
	name = "renamed",
	dest = "bin/foo",
)`,
		},
		{
			name: "icu_renamed_binary absolute dest",
			bazel: `icu_renamed_binary(
	name = "renamed",
	binary = ":bin",
	dest = "/bin/foo",
)`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			if _, err := bazelToGN(f); err == nil {
				t.Fatalf("Expected error converting invalid Bazel target, got nil:\n%s", tc.bazel)
			}
		})
	}
}

func TestIcuRustResourceAndRenamedBinaryConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "icu_resource with src/dest and @fuchsia_icu_config icudtl.dat",
			bazel: `icu_resource(
	name = "icudtl_versioned",
	src = "@fuchsia_icu_config//default:icudtl.dat",
	dest = "data/icudt||icu_major_version_number||l.dat",
)

icu_resource(
	name = "custom_res",
	sources = ["res/a.dat"],
	outputs = ["data/{{source_file_part}}"],
)`,
			wantGN: `icu_resource("icudtl_versioned") {
	sources = [
		"//third_party/icu/default/common/icudtl.dat",
	]
	outputs = [
		"data/icudt||icu_major_version_number||l.dat",
	]
}
icu_resource("custom_res") {
	sources = [
		"res/a.dat",
	]
	outputs = [
		"data/{{source_file_part}}",
	]
}`,
		},
		{
			name: "icu_renamed_binary same-file output_name and cross-package gn_source",
			bazel: `icu_executable(
	name = "bin",
	srcs = ["main.cc"],
	output_name = "local_daemon",
)

icu_renamed_binary(
	name = "renamed_local",
	binary = ":bin",
	dest = "bin/fused_daemon",
)

icu_renamed_binary(
	name = "renamed_a11y_manager",
	binary = "//src/ui/a11y/bin/a11y_manager:bin",
	dest = "bin/intl_services",
	gn_source = "$root_out_dir/a11y_manager",
)`,
			wantGN: `icu_executable("bin") {
	sources = [
		"main.cc",
	]
	output_name = "local_daemon"
}
icu_renamed_binary("renamed_local") {
	source = "$root_out_dir/local_daemon"
	icu_source_deps = [
		":bin",
	]
	dest = "bin/fused_daemon"
}
icu_renamed_binary("renamed_a11y_manager") {
	source = "$root_out_dir/a11y_manager"
	icu_source_deps = [
		"//src/ui/a11y/bin/a11y_manager:bin",
	]
	dest = "bin/intl_services"
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			lines, err := bazel2gn.FileToGN(f)
			if err != nil {
				t.Fatalf("Unexpected failure converting Bazel build targets: %v", err)
			}
			gotGN := strings.Join(lines, "\n")
			if diff := cmp.Diff(gotGN, tc.wantGN); diff != "" {
				t.Errorf("Diff found after GN conversion (-got +want):\n%s\nBazel source:\n%s", diff, tc.bazel)
			}
		})
	}
}

func TestIcuRenamedBinaryRejectsIcuRustcBinary(t *testing.T) {
	bazel := `icu_rustc_binary(
	name = "bin",
	srcs = ["src/main.rs"],
	output_name = "local_daemon",
)

icu_renamed_binary(
	name = "renamed",
	binary = ":bin",
	dest = "bin/fused_daemon",
)`
	f := toSyntaxFile(t, bazel)
	if _, err := bazel2gn.FileToGN(f); err == nil || !strings.Contains(err.Error(), "only icu_executable sources are supported") {
		t.Errorf("FileToGN() error = %v, want icu_rustc_binary rejection. Bazel source:\n%s", err, bazel)
	}
}

func TestExcludeToolchainTagsAttr(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantGN  string
		wantErr string
	}{
		{
			name: "icu_rustc_binary with exclude_toolchain_tags",
			bazel: `icu_rustc_binary(
	name = "bin",
	srcs = ["src/main.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["instrumented"],
)`,
			wantGN: `icu_rustc_binary("bin") {
	sources = [
		"src/main.rs",
	]
	edition = "2024"
	exclude_toolchain_tags = [
		"instrumented",
	]
}`,
		},
		{
			name: "rustc_binary with exclude_toolchain_tags",
			bazel: `rustc_binary(
	name = "bin",
	srcs = ["main.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["asan", "heapdump"],
)`,
			wantGN: `rustc_binary("bin") {
	sources = [
		"main.rs",
	]
	edition = "2024"
	exclude_toolchain_tags = [
		"asan",
		"heapdump",
	]
}`,
		},
		{
			name: "rustc_test with exclude_toolchain_tags",
			bazel: `rustc_test(
	name = "my_pkg_bin_test",
	srcs = ["main.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["asan", "hwasan"],
)`,
			wantGN: `rustc_test("my_pkg_bin_test") {
	sources = [
		"main.rs",
	]
	edition = "2024"
	exclude_toolchain_tags = [
		"asan",
		"hwasan",
	]
}`,
		},
		{
			name: "host_rustc_test with exclude_toolchain_tags",
			bazel: `host_rustc_test(
	name = "host_test",
	srcs = ["main.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["asan"],
)`,
			wantGN: `if (is_host) {
	rustc_test("host_test") {
		sources = [
			"main.rs",
		]
		edition = "2024"
		exclude_toolchain_tags = [
			"asan",
		]
	}
}`,
		},
		{
			name: "rustc_cdylib with exclude_toolchain_tags",
			bazel: `rustc_cdylib(
	name = "my_cdylib",
	srcs = ["lib.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["heapdump"],
)`,
			wantGN: `rustc_cdylib("my_cdylib") {
	sources = [
		"lib.rs",
	]
	edition = "2024"
	exclude_toolchain_tags = [
		"heapdump",
	]
}`,
		},
		{
			name: "rust_driver with exclude_toolchain_tags",
			bazel: `rust_driver(
	name = "my_driver",
	srcs = ["lib.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["heapdump"],
)`,
			wantGN: `fuchsia_rust_driver("my_driver") {
	sources = [
		"lib.rs",
	]
	edition = "2024"
	exclude_toolchain_tags = [
		"heapdump",
	]
}`,
		},
		{
			name: "rustc_dylib with exclude_toolchain_tags",
			bazel: `rustc_dylib(
	name = "my_dylib",
	srcs = ["lib.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["instrumented"],
)`,
			wantGN: `rustc_dylib("my_dylib") {
	sources = [
		"lib.rs",
	]
	edition = "2024"
	exclude_toolchain_tags = [
		"instrumented",
	]
}`,
		},
		{
			name: "fuchsia_rust_dso with exclude_toolchain_tags",
			bazel: `fuchsia_rust_dso(
	name = "my_rust_dso",
	srcs = ["lib.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["instrumented"],
)`,
			wantGN: `fuchsia_rust_dso("my_rust_dso") {
	sources = [
		"lib.rs",
	]
	edition = "2024"
	exclude_toolchain_tags = [
		"instrumented",
	]
}`,
		},
		{
			name: "rustc_library with with_unit_tests and exclude_toolchain_tags",
			bazel: `rustc_library(
	name = "my_lib",
	srcs = ["lib.rs"],
	edition = "2024",
	with_unit_tests = True,
	exclude_toolchain_tags = ["asan"],
)`,
			wantGN: `rustc_library("my_lib") {
	sources = [
		"lib.rs",
	]
	edition = "2024"
	with_unit_tests = true
	exclude_toolchain_tags = [
		"asan",
	]
}`,
		},
		{
			name: "rustc_library with with_host_unit_tests and disable_instrumentation",
			bazel: `rustc_library(
	name = "my_host_lib",
	srcs = ["lib.rs"],
	edition = "2024",
	with_host_unit_tests = True,
	disable_instrumentation = True,
)`,
			wantGN: `rustc_library("my_host_lib") {
	sources = [
		"lib.rs",
	]
	edition = "2024"
	with_unit_tests = true
	exclude_toolchain_tags = [ "instrumented" ]
}`,
		},
		{
			name: "fx_cc_binary with exclude_toolchain_tags",
			bazel: `fx_cc_binary(
	name = "cc_bin",
	srcs = ["main.cc"],
	exclude_toolchain_tags = ["custom-runtime"],
)`,
			wantGN: `executable("cc_bin") {
	sources = [
		"main.cc",
	]
	exclude_toolchain_tags = [
		"custom-runtime",
	]
}`,
		},
		{
			name: "fx_cc_shared_library with exclude_toolchain_tags",
			bazel: `fx_cc_shared_library(
	name = "cc_shlib",
	deps = [":lib"],
	exclude_toolchain_tags = ["asan"],
)`,
			wantGN: `shared_library("cc_shlib") {
	public_deps = [
		":lib",
	]
	exclude_toolchain_tags = [
		"asan",
	]
}`,
		},
		{
			name: "fx_cc_test_binary with exclude_toolchain_tags",
			bazel: `fx_cc_test_binary(
	name = "cc_test",
	srcs = ["main.cc"],
	exclude_toolchain_tags = ["asan"],
)`,
			wantGN: `cc_test_executable("cc_test") {
	sources = [
		"main.cc",
	]
	exclude_toolchain_tags = [
		"asan",
	]
	testonly = true
	emit_tool_path = false
}`,
		},
		{
			name: "cc_binary_host_tool with exclude_toolchain_tags",
			bazel: `cc_binary_host_tool(
	name = "host_cc_bin",
	srcs = ["main.cc"],
	exclude_toolchain_tags = ["asan"],
)`,
			wantGN: `executable("host_cc_bin") {
	sources = [
		"main.cc",
	]
	exclude_toolchain_tags = [
		"asan",
	]
}`,
		},
		{
			name: "fuchsia_cc_dso with exclude_toolchain_tags",
			bazel: `fuchsia_cc_dso(
	name = "my_cc_dso",
	is_async = True,
	srcs = ["main.cc"],
	exclude_toolchain_tags = ["instrumented"],
)`,
			wantGN: `fuchsia_cc_dso("my_cc_dso") {
	async = true
	sources = [
		"main.cc",
	]
	exclude_toolchain_tags = [
		"instrumented",
	]
}`,
		},
		{
			name: "fx_cc_library unsupported",
			bazel: `fx_cc_library(
	name = "cc_lib",
	srcs = ["main.cc"],
	exclude_toolchain_tags = ["asan"],
)`,
			wantErr: "exclude_toolchain_tags is not supported on fx_cc_library",
		},
		{
			name: "rustc_proc_macro unsupported",
			bazel: `rustc_proc_macro(
	name = "proc_macro",
	srcs = ["lib.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["asan"],
)`,
			wantErr: "exclude_toolchain_tags is not supported on rustc_proc_macro",
		},
		{
			name: "icu_rustc_library unsupported for exclude_toolchain_tags",
			bazel: `icu_rustc_library(
	name = "icu_lib",
	srcs = ["lib.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["asan"],
)`,
			wantErr: "exclude_toolchain_tags is not supported on icu_rustc_library",
		},
		{
			name: "icu_rustc_library unsupported for disable_instrumentation",
			bazel: `icu_rustc_library(
	name = "icu_lib",
	srcs = ["lib.rs"],
	edition = "2024",
	disable_instrumentation = True,
)`,
			wantErr: "disable_instrumentation is not supported on icu_rustc_library",
		},
		{
			name: "rust_binary unsupported for exclude_toolchain_tags",
			bazel: `rust_binary(
	name = "bin",
	srcs = ["main.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["asan"],
)`,
			wantErr: "exclude_toolchain_tags is not supported on rust_binary",
		},
		{
			name: "rust_binary unsupported for disable_instrumentation",
			bazel: `rust_binary(
	name = "bin",
	srcs = ["main.rs"],
	edition = "2024",
	disable_instrumentation = True,
)`,
			wantErr: "disable_instrumentation is not supported on rust_binary",
		},
		{
			name: "rust_library unsupported for exclude_toolchain_tags",
			bazel: `rust_library(
	name = "lib",
	srcs = ["lib.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["asan"],
)`,
			wantErr: "exclude_toolchain_tags is not supported on rust_library",
		},
		{
			name: "rustc_library without with_unit_tests",
			bazel: `rustc_library(
	name = "my_lib",
	srcs = ["lib.rs"],
	edition = "2024",
	exclude_toolchain_tags = ["asan"],
)`,
			wantErr: "exclude_toolchain_tags is only supported on rustc_library when with_unit_tests is set",
		},
		{
			name: "rustc_library with with_unit_tests=False",
			bazel: `rustc_library(
	name = "my_lib",
	srcs = ["lib.rs"],
	edition = "2024",
	with_unit_tests = False,
	exclude_toolchain_tags = ["asan"],
)`,
			wantErr: "exclude_toolchain_tags is only supported on rustc_library when with_unit_tests is set",
		},
		{
			name: "empty exclude_toolchain_tags",
			bazel: `rustc_binary(
	name = "bin",
	srcs = ["main.rs"],
	edition = "2024",
	exclude_toolchain_tags = [],
)`,
			wantErr: "exclude_toolchain_tags cannot be empty",
		},
		{
			name: "exclude_toolchain_tags empty item",
			bazel: `rustc_binary(
	name = "bin",
	srcs = ["main.rs"],
	edition = "2024",
	exclude_toolchain_tags = [""],
)`,
			wantErr: "exclude_toolchain_tags list item cannot be empty string",
		},
		{
			name: "exclude_toolchain_tags non-string item",
			bazel: `rustc_binary(
	name = "bin",
	srcs = ["main.rs"],
	edition = "2024",
	exclude_toolchain_tags = [123],
)`,
			wantErr: "exclude_toolchain_tags list item must be a string literal",
		},
		{
			name: "exclude_toolchain_tags not a list",
			bazel: `rustc_binary(
	name = "bin",
	srcs = ["main.rs"],
	edition = "2024",
	exclude_toolchain_tags = "asan",
)`,
			wantErr: "exclude_toolchain_tags must be a list of strings",
		},
		{
			name: "contradictory exclude_toolchain_tags and disable_instrumentation",
			bazel: `fx_cc_binary(
	name = "bin",
	srcs = ["main.cc"],
	disable_instrumentation = True,
	exclude_toolchain_tags = ["instrumented"],
)`,
			wantErr: "specifies multiple contradictory ways to set exclude_toolchain_tags",
		},
		{
			name: "contradictory exclude_toolchain_tags and tags",
			bazel: `rustc_binary(
	name = "bin",
	srcs = ["main.rs"],
	edition = "2024",
	tags = ['exclude_toolchain_tags=asan'],
	exclude_toolchain_tags = ["asan"],
)`,
			wantErr: "specifies multiple contradictory ways to set exclude_toolchain_tags",
		},
		{
			name: "contradictory exclude_toolchain_tags and raw_attribute",
			bazel: `# @bazel2gn:raw_attribute:exclude_toolchain_tags = [ "asan" ]
fx_cc_binary(
	name = "bin",
	srcs = ["main.cc"],
	exclude_toolchain_tags = ["asan"],
)`,
			wantErr: "specifies multiple contradictory ways to set exclude_toolchain_tags",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			gotGN, err := bazelToGN(f)
			if tc.wantErr != "" {
				if err == nil {
					t.Fatalf("Expected error containing %q, got nil (gotGN:\n%s)", tc.wantErr, gotGN)
				}
				if !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("Expected error containing %q, got: %v", tc.wantErr, err)
				}
				return
			}
			if err != nil {
				t.Fatalf("Unexpected error: %v", err)
			}
			if diff := cmp.Diff(tc.wantGN, gotGN); diff != "" {
				t.Errorf("Mismatch (-want +got):\n%s", diff)
			}
		})
	}
}

func TestRedundantSkipAnnotations(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			name: "redundant skip on load",
			bazel: `# @bazel2gn:skip
load("//build/bazel/rules:foo.bzl", "foo")`,
			wantErr: "redundant `# @bazel2gn:skip`",
		},
		{
			name: "redundant skip on package",
			bazel: `# @bazel2gn:skip
package(default_visibility = ["//visibility:public"])`,
			wantErr: "redundant `# @bazel2gn:skip`",
		},
		{
			name: "redundant skip on noGNEquivalent rule",
			bazel: `# @bazel2gn:skip
test_suite(
	name = "tests",
	tests = [":foo_test"],
)`,
			wantErr: "redundant `# @bazel2gn:skip`",
		},
		{
			name: "redundant skip on fx_packaged_binary",
			bazel: `fx_cc_binary(
	name = "foo",
	srcs = ["foo.cc"],
)

# @bazel2gn:skip
fx_packaged_binary(
	name = "foo_bin",
	binary = ":foo",
)`,
			wantErr: "redundant `# @bazel2gn:skip`",
		},
		{
			name: "redundant skip on non-test fx_package",
			bazel: `# @bazel2gn:skip
fx_package(
	name = "foo_pkg",
	components = [":foo_comp"],
)`,
			wantErr: "redundant `# @bazel2gn:skip`",
		},
		{
			name: "redundant skip on standalone fx_test",
			bazel: `# @bazel2gn:skip
fx_test(
	name = "foo_test",
	package = ":foo_pkg",
)`,
			wantErr: "redundant `# @bazel2gn:skip`",
		},
		{
			name: "redundant skip on fx_test with skipped test fx_package",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "comp",
	compiled_manifest = ":manifest",
)

# @bazel2gn:skip
fx_package(
	name = "foo_pkg",
	test_components = [":comp"],
)

# @bazel2gn:skip
fx_test(
	name = "foo_test",
	package = ":foo_pkg",
)`,
			wantErr: "redundant `# @bazel2gn:skip`",
		},
		{
			name: "redundant skip on fx_component_manifest referenced only by skipped component",
			bazel: `# @bazel2gn:skip
fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

# @bazel2gn:skip
fx_component(
	name = "comp",
	compiled_manifest = ":manifest",
)`,
			wantErr: "redundant `# @bazel2gn:skip`",
		},
		{
			name: "allowed skip on normal rule",
			bazel: `# @bazel2gn:skip
fx_cc_binary(
	name = "foo",
	srcs = ["foo.cc"],
)`,
		},
		{
			name: "allowed skip on test fx_package",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "comp",
	compiled_manifest = ":manifest",
)

# @bazel2gn:skip
fx_package(
	name = "foo_pkg",
	test_components = [":comp"],
)`,
		},
		{
			name: "allowed skip on fx_test paired with converted test fx_package",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "comp",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo_pkg",
	test_components = [":comp"],
)

# @bazel2gn:skip
fx_test(
	name = "foo_test",
	package = ":foo_pkg",
)`,
		},
		{
			name: "allowed skip on standalone fx_component_manifest",
			bazel: `# @bazel2gn:skip
fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)`,
		},
		{
			name: "allowed skip on fx_component_manifest referenced by both skipped and converted components",
			bazel: `# @bazel2gn:skip
fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

# @bazel2gn:skip
fx_component(
	name = "skipped_comp",
	compiled_manifest = ":manifest",
)

fx_component(
	name = "converted_comp",
	compiled_manifest = ":manifest",
)`,
		},
		{
			name: "allowed skip on fx_package with non-literal test_components",
			bazel: `# @bazel2gn:skip
fx_package(
	name = "foo_pkg",
	test_components = COMPONENTS,
)`,
		},
		{
			name: "redundant skip on conforming cml_shard",
			bazel: `# @bazel2gn:skip
cml_shard(
	name = "foo.shard",
	shard = "foo.shard.cml",
)`,
			wantErr: "redundant `# @bazel2gn:skip`",
		},
		{
			name: "allowed skip on non-conforming cml_shard",
			bazel: `# @bazel2gn:skip
cml_shard(
	name = "foo_shard",
	shard = "meta/foo.shard.cml",
)`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			_, err := bazel2gn.FileToGN(f)
			if tc.wantErr != "" {
				if err == nil {
					t.Fatalf("FileToGN() succeeded, want error containing %q", tc.wantErr)
				}
				if !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("FileToGN() error = %q, want substring %q", err.Error(), tc.wantErr)
				}
				return
			}
			if err != nil {
				t.Fatalf("FileToGN() unexpected error: %s", err)
			}
		})
	}
}
