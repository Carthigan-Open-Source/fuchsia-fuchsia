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

func TestFxTestPackageFileToGN(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "explicit test package chain",
			bazel: `fx_cc_binary(
	name = "foo_unittests",
	testonly = True,
	srcs = ["foo_unittest.cc"],
	tags = ["manual"],
)

fx_packaged_binary(
	name = "foo_unittests_packaged_bin",
	testonly = True,
	binary = ":foo_unittests",
	binary_name = "foo_unittests",
)

fx_component_manifest(
	name = "foo-tests-manifest",
	testonly = True,
	component_name = "foo-tests",
	manifest = "meta/foo_unittests.cml",
)

fx_test_component(
	name = "foo-tests-component",
	compiled_manifest = ":foo-tests-manifest",
	deps = [":foo_unittests_packaged_bin"],
)

fx_package(
	name = "foo-tests-package",
	package_name = "foo-tests",
	test_components = [":foo-tests-component"],
)

fx_test(
	name = "foo-tests",
	package = ":foo-tests-package",
)`,
			wantGN: `executable("foo_unittests") {
	testonly = true
	sources = [
		"foo_unittest.cc",
	]
}
fuchsia_component_manifest("foo-tests-manifest") {
	testonly = true
	component_name = "foo-tests"
	manifest = "meta/foo_unittests.cml"
}
fuchsia_test_component("foo-tests-component") {
	cm_label = ":foo-tests-manifest"
	deps = [
		":foo_unittests",
	]
}
fuchsia_test_package("foo-tests-package") {
	package_name = "foo-tests-gn"
	test_components = [
		":foo-tests-component",
	]
}`,
		},
		{
			name: "test package without package_name or fx_test",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
	visibility = ["//src:__subpackages__"],
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	manifest = "meta/foo.cml"
}
fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	visibility = [
		":*",
		"//src/*",
	]
}`,
		},
		{
			name: "test package with package validation opt-outs",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
	validate_elf_binaries = False,
	validate_structured_config = False,
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	manifest = "meta/foo.cml"
}
fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	disable_elf_binaries_checks = true
	validate_structured_config = false
}`,
		},
		{
			name: "test package with explicit True package validations",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
	validate_elf_binaries = True,
	validate_structured_config = True,
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	manifest = "meta/foo.cml"
}
fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	disable_elf_binaries_checks = false
	validate_structured_config = true
}`,
		},
		{
			name: "test package with components, subpackages and test specs",
			bazel: `fx_test_component(
	name = "test-component",
	compiled_manifest = ":test-manifest",
)

fx_component_manifest(
	name = "test-manifest",
	manifest = "meta/test.cml",
)

fx_package(
	name = "foo-tests",
	components = ["//src/foo:component"],
	subpackages = ["//src/bar:package"],
	test_components = [
		":test-component",
		# @bazel2gn:skip
		":bazel-only-test-component",
	],
)

fx_test(
	name = "foo-test",
	environments = [
		"//build/testing/environments:aemu_env",
		"//build/testing/environments:nuc11_env",
	],
	max_log_severity = "ERROR",
	min_log_severity = "DEBUG",
	package = ":foo-tests",
)`,
			wantGN: `fuchsia_component_manifest("test-manifest") {
	manifest = "meta/test.cml"
}
fuchsia_test_component("test-component") {
	cm_label = ":test-manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":test-component",
	]
	deps = [
		"//src/foo:component",
	]
	subpackages = [
		"//src/bar:package",
	]
	test_specs = {
		environments = [
			aemu_env,
			nuc11_env,
		]
		log_settings = {
			max_severity = "ERROR"
			min_severity = "DEBUG"
		}
	}
}`,
		},
		{
			name: "fx_test log_settings keep the position of the first severity",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	min_log_severity = "TRACE",
	environments = ["//build/testing/environments:emu_env"],
	package = ":foo-tests",
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	test_specs = {
		log_settings = {
			min_severity = "TRACE"
		}
		environments = [
			emu_env,
		]
	}
}`,
		},
		{
			name: "build_only test",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	build_only = True,
	package = ":foo-tests",
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	test_specs = {
		build_only = true
	}
}`,
		},
		{
			name: "create_no_exception_channel true",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	create_no_exception_channel = True,
	package = ":foo-tests",
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	test_specs = {
		create_no_exception_channel = true
	}
}`,
		},
		{
			name: "create_no_exception_channel false",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	create_no_exception_channel = False,
	package = ":foo-tests",
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
}`,
		},
		{
			name: "fx_test parallel",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	environments = ["//build/testing/environments:emu_env"],
	package = ":foo-tests",
	parallel = 4,
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	test_specs = {
		environments = [
			emu_env,
		]
		parallel = 4
	}
}`,
		},
		{
			name: "fx_test parallel zero is omitted",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	parallel = 0,
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
}`,
		},
		{
			name: "fx_test package_resolution_timeout_secs",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	package_resolution_timeout_secs = 660,
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	test_specs = {
		package_resolution_timeout_secs = 660
	}
}`,
		},
		{
			name: "fx_test package_resolution_timeout_secs zero is omitted",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	package_resolution_timeout_secs = 0,
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
}`,
		},
		{
			name: "fx_test test_type is set on test components",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_test_component(
	name = "system-component",
	compiled_manifest = ":manifest",
	test_type = "system",
)

fx_package(
	name = "foo-tests",
	test_components = [
		":component",
		":system-component",
	],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	test_type = "system",
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
	test_type = "system"
}
fuchsia_test_component("system-component") {
	cm_label = ":manifest"
	test_type = "system"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
		":system-component",
	]
}`,
		},
		{
			name: "fx_unittest_component test component",
			bazel: `rustc_test(
	name = "foo_test",
	srcs = ["src/lib.rs"],
)

fx_unittest_component(
	name = "foo-test-component",
	binary = ":foo_test",
	component_name = "foo-test",
	visibility = ["//src:__subpackages__"],
)

# Not in a converted test package.
fx_unittest_component(
	name = "other-test-component",
	binary = ":foo_test",
)

fx_package(
	name = "foo-tests",
	test_components = [":foo-test-component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	test_type = "system",
)`,
			wantGN: `rustc_test("foo_test") {
	sources = [
		"src/lib.rs",
	]
}
fuchsia_unittest_component("foo-test-component") {
	deps = [
		":foo_test",
	]
	component_name = "foo-test"
	visibility = [
		":*",
		"//src/*",
	]
	test_type = "system"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":foo-test-component",
	]
}`,
		},
		{
			name: "fx_package without test_components is ignored",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "package",
	components = [":component"],
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	manifest = "meta/foo.cml"
}
fuchsia_component("component") {
	cm_label = ":manifest"
}`,
		},
		{
			name: "test package with single renamed_subpackage",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	renamed_subpackages = {
		"puppet": "//src/diagnostics/validator/logs/encoding/puppet/rust",
	},
	test_components = [":component"],
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	renameable_subpackages = [
		{
			name = "puppet"
			package = "//src/diagnostics/validator/logs/encoding/puppet/rust"
		},
	]
}`,
		},
		{
			name: "test package with combined subpackages and multiple renamed_subpackages",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	renamed_subpackages = {
		"zeta": ":local_subpkg",
		"alpha": "//third_party/rust_crates/vendor:anyhow",
		"overwritten-path": "//src/baz:pkg",  # @bazel2gn:path_overwrite://src/gn_only:pkg
		"overwritten-raw": "//src/raw:pkg",  # @bazel2gn:raw_overwrite:gn_subpkg_var
	},
	subpackages = ["//src/bar:package"],
	test_components = [":component"],
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	subpackages = [
		"//src/bar:package",
	]
	renameable_subpackages = [
		{
			name = "zeta"
			package = ":local_subpkg"
		},
		{
			name = "alpha"
			package = "//third_party/rust_crates:anyhow"
		},
		{
			name = "overwritten-path"
			package = "//src/gn_only:pkg"
		},
		{
			name = "overwritten-raw"
			package = gn_subpkg_var
		},
	]
}`,
		},
		{
			name: "test package with skipped renamed_subpackages entries",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	renamed_subpackages = {
		# @bazel2gn:skip
		"bazel-only-before": ":bazel_pkg_1",
		"kept": ":kept_pkg",
		"bazel-only-suffix": ":bazel_pkg_2",  # @bazel2gn:skip
	},
	test_components = [":component"],
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	renameable_subpackages = [
		{
			name = "kept"
			package = ":kept_pkg"
		},
	]
}`,
		},
		{
			name: "test package with all renamed_subpackages entries skipped or empty",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests-all-skipped",
	renamed_subpackages = {
		# @bazel2gn:skip
		"bazel-only": ":bazel_pkg",
	},
	test_components = [":component"],
)

fx_package(
	name = "foo-tests-attr-skipped",
	# @bazel2gn:skip
	renamed_subpackages = {
		"bazel-only": ":bazel_pkg",
	},
	test_components = [":component"],
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests-all-skipped") {
	package_name = "foo-tests-all-skipped-gn"
	test_components = [
		":component",
	]
}
fuchsia_test_package("foo-tests-attr-skipped") {
	package_name = "foo-tests-attr-skipped-gn"
	test_components = [
		":component",
	]
}`,
		},
		{
			name: "test package with select on renamed_subpackages",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	renamed_subpackages = select({
		"@platforms//cpu:x86_64": {
			"puppet": ":x64_puppet",
		},
		"//conditions:default": {
			"puppet": ":default_puppet",
		},
	}),
	test_components = [":component"],
)`,
			wantGN: `fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	if (current_cpu == "x64") {
		renameable_subpackages = [
			{
				name = "puppet"
				package = ":x64_puppet"
			},
		]
	} else {
		renameable_subpackages = [
			{
				name = "puppet"
				package = ":default_puppet"
			},
		]
	}
}`,
		},
		{
			name: "test package with DriverTestRealm component and resource constants",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	components = [":driver"] + DRIVER_TEST_REALM_COMPONENTS,
	resources = DRIVER_TEST_REALM_RESOURCES,
	test_components = [":component"],
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	manifest = "meta/foo.cml"
}
fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	deps = [
		":driver",
		"//sdk/lib/driver_test_realm",
	]
}`,
		},
		{
			name: "test package with no-driver-manager and test-fshost constants",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	components = DRIVER_TEST_REALM_COMPONENTS_NO_DRIVER_MANAGER + ([":driver"] + TEST_FSHOST_COMPONENTS),
	resources = DRIVER_TEST_REALM_RESOURCES + [":data"],
	test_components = [":component"],
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	manifest = "meta/foo.cml"
}
fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	deps = [
		"//sdk/lib/driver_test_realm:driver_test_realm_no_driver_manager",
		":driver",
		"//src/storage/fshost/testing:test-fshost",
		":data",
	]
}`,
		},
		{
			name: "test package keeps other list variables",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	components = [":driver"] + DRIVER_TEST_REALM_COMPONENTS + OTHER_COMPONENTS,
	test_components = [":component"],
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	manifest = "meta/foo.cml"
}
fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	deps = [
		":driver",
		"//sdk/lib/driver_test_realm",
	] + OTHER_COMPONENTS
}`,
		},
		{
			name: "test package omits empty operand for variable plus DRIVER_TEST_REALM_RESOURCES",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	components = OTHER_COMPONENTS + DRIVER_TEST_REALM_COMPONENTS,
	resources = DRIVER_TEST_REALM_RESOURCES,
	test_components = [":component"],
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	manifest = "meta/foo.cml"
}
fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	deps = OTHER_COMPONENTS + [
		"//sdk/lib/driver_test_realm",
	]
}`,
		},
		{
			name: "test package falls back to driver_shared_libraries when DRIVER_TEST_REALM_RESOURCES has no component constant",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	components = [":driver"],
	resources = DRIVER_TEST_REALM_RESOURCES,
	test_components = [":component"],
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	manifest = "meta/foo.cml"
}
fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	deps = [
		":driver",
		"//src/devices/bin/driver_manager:driver_shared_libraries",
	]
}`,
		},
		{
			name: "test package with DRIVER_TEST_REALM_RESOURCES alone",
			bazel: `fx_component_manifest(
	name = "manifest",
	manifest = "meta/foo.cml",
)

fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	resources = DRIVER_TEST_REALM_RESOURCES,
	test_components = [":component"],
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	manifest = "meta/foo.cml"
}
fuchsia_test_component("component") {
	cm_label = ":manifest"
}
fuchsia_test_package("foo-tests") {
	package_name = "foo-tests-gn"
	test_components = [
		":component",
	]
	deps = [
		"//src/devices/bin/driver_manager:driver_shared_libraries",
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

func TestFxTestPackageErrors(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			name: "unsupported fx_package attribute",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	tools = [":tool"],
	test_components = [":component"],
)`,
			wantErr: `attribute "tools"`,
		},
		{
			name: "test_components is not a list literal",
			bazel: `fx_package(
	name = "foo-tests",
	test_components = COMPONENTS,
)`,
			wantErr: "expected list literal for fx_package test_components",
		},
		{
			name: "multiple fx_test targets for one package",
			bazel: `fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
)

fx_test(
	name = "foo-test-2",
	package = ":foo-tests",
)`,
			wantErr: "is the package of 2 fx_test targets",
		},
		{
			name: "custom fx_test environment",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	environments = [":custom_env"],
	package = ":foo-tests",
)`,
			wantErr: "only environments in",
		},
		{
			name: "unsupported fx_test attribute",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	args = ["--foo"],
	package = ":foo-tests",
)`,
			wantErr: `attribute "args" of fx_test`,
		},
		{
			name: "non-boolean fx_package validate_elf_binaries",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
	validate_elf_binaries = "no",
)`,
			wantErr: "validate_elf_binaries must be True or False",
		},
		{
			name: "non-boolean fx_package validate_structured_config",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
	validate_structured_config = "no",
)`,
			wantErr: "validate_structured_config must be True or False",
		},
		{
			name: "non-boolean fx_test build_only",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	build_only = "yes",
	package = ":foo-tests",
)`,
			wantErr: "build_only must be True or False",
		},
		{
			name: "non-boolean fx_test create_no_exception_channel",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	create_no_exception_channel = "yes",
	package = ":foo-tests",
)`,
			wantErr: "create_no_exception_channel must be True or False",
		},
		{
			name: "non-literal fx_test test_type",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	test_type = TEST_TYPE,
)`,
			wantErr: `fx_test "foo-test" test_type:`,
		},
		{
			name: "unsupported fx_test_component attribute",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
	moniker = "/core/foo",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)`,
			wantErr: `attribute "moniker"`,
		},
		{
			name: "skipped test component in converted package",
			bazel: `# @bazel2gn:skip
fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)`,
			wantErr: "isn't an un-skipped fx_test_component, fx_test_component_with_expectations, or fx_unittest_component",
		},
		{
			name: "undefined test component in converted package",
			bazel: `fx_package(
	name = "foo-tests",
	test_components = [":component"],
)`,
			wantErr: "isn't an un-skipped fx_test_component, fx_test_component_with_expectations, or fx_unittest_component",
		},
		{
			name: "unsupported fx_unittest_component attribute",
			bazel: `fx_unittest_component(
	name = "component",
	binary = ":foo_test",
	moniker = "/core/foo",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)`,
			wantErr: `attribute "moniker" of fx_unittest_component`,
		},
		{
			name: "raw_attribute on fx_package",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

# @bazel2gn:raw_attribute:testonly = true
fx_package(
	name = "foo-tests",
	test_components = [":component"],
)`,
			wantErr: "raw_attribute annotation is not supported on fx_package",
		},
		{
			name: "raw_attribute on fx_unittest_component",
			bazel: `# @bazel2gn:raw_attribute:testonly = true
fx_unittest_component(
	name = "component",
	binary = ":foo_test",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)`,
			wantErr: "raw_attribute annotation is not supported on fx_unittest_component",
		},
		{
			name: "conflicting test_type",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
	test_type = "starnix",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	test_type = "system",
)`,
			wantErr: `test_type "starnix" conflicts with test_type "system"`,
		},
		{
			name: "conflicting test_type across fx_packages",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
)

fx_package(
	name = "foo-system-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-system-test",
	package = ":foo-system-tests",
	test_type = "system",
)`,
			wantErr: "in fx_packages whose fx_tests have different test_type",
		},
		{
			name: "fx_test test_type with cross-package test component",
			bazel: `fx_package(
	name = "foo-tests",
	test_components = ["//other/pkg:component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	test_type = "system",
)`,
			wantErr: `has test component "//other/pkg:component" from another package`,
		},
		{
			name: "fx_test negative parallel",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	parallel = -1,
)`,
			wantErr: "parallel must be non-negative",
		},
		{
			name: "fx_test non-integer parallel",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	parallel = "4",
)`,
			wantErr: "expected an integer literal",
		},
		{
			name: "fx_test negative package_resolution_timeout_secs",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	package_resolution_timeout_secs = -1,
)`,
			wantErr: "package_resolution_timeout_secs must be non-negative",
		},
		{
			name: "fx_test non-integer package_resolution_timeout_secs",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	test_components = [":component"],
)

fx_test(
	name = "foo-test",
	package = ":foo-tests",
	package_resolution_timeout_secs = "660",
)`,
			wantErr: "expected an integer literal",
		},
		{
			name: "renamed_subpackages non-dict expression",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	renamed_subpackages = [":pkg"],
	test_components = [":component"],
)`,
			wantErr: "expected dictionary literal or select() for renamed_subpackages",
		},
		{
			name: "renamed_subpackages empty key",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	renamed_subpackages = {
		"": ":pkg",
	},
	test_components = [":component"],
)`,
			wantErr: "renamed_subpackages key must not be empty",
		},
		{
			name: "renamed_subpackages non-string key",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	renamed_subpackages = {
		KEY_NAME: ":pkg",
	},
	test_components = [":component"],
)`,
			wantErr: "renamed_subpackages key: expected a string literal",
		},
		{
			name: "renamed_subpackages empty value",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	renamed_subpackages = {
		"puppet": "",
	},
	test_components = [":component"],
)`,
			wantErr: `renamed_subpackages value for "puppet": subpackage label must not be empty`,
		},
		{
			name: "renamed_subpackages non-string value",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	renamed_subpackages = {
		"puppet": 123,
	},
	test_components = [":component"],
)`,
			wantErr: `renamed_subpackages value for "puppet": expected a string literal`,
		},
		{
			name: "renamed_subpackages select with non-dict branch",
			bazel: `fx_test_component(
	name = "component",
	compiled_manifest = ":manifest",
)

fx_package(
	name = "foo-tests",
	renamed_subpackages = select({
		"@platforms//cpu:x86_64": [":pkg"],
		"//conditions:default": {},
	}),
	test_components = [":component"],
)`,
			wantErr: "expected dictionary literal for renamed_subpackages",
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
