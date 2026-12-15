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

func TestFuzzingRulesToGN(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantGN  string
		wantErr string
	}{
		{
			name: "C++ fuzzer, component, and package",
			bazel: `
cc_fuzzer(
    name = "syslog-fuzzer",
    srcs = ["fuzz.cc"],
    output_name = "syslog_fuzzer_bin",
    expect_includes_deps = ["//src/sys/fuzzing/libfuzzer:libfuzzer_includes"],
    target_compatible_with = ["@platforms//os:fuchsia"],
    deps = [
        "//sdk/lib/syslog/cpp",
        "//zircon/system/ulib/zircon-internal",
    ],
)

fuzzer_component(
    name = "syslog-fuzzer-component",
    component_name = "syslog-fuzzer",
    includes = ["//sdk/lib/syslog:client.shard"],
    manifest = "meta/syslog-fuzzer.cml",
    deps = [":syslog-fuzzer"],
)

fuzzer_package(
    name = "syslog-fuzzers",
    cpp_fuzzer_components = [":syslog-fuzzer-component"],
    visibility = ["//src/devices:__pkg__"],
)
`,
			wantGN: `if (is_fuchsia) {
	cpp_fuzzer("syslog-fuzzer") {
		sources = [
			"fuzz.cc",
		]
		output_name = "syslog_fuzzer_bin"
		expect_includes_deps = [
			"//src/sys/fuzzing/libfuzzer:libfuzzer_includes",
		]
		deps = [
			"//sdk/lib/syslog/cpp",
			"//zircon/system/ulib/zircon-internal",
		]
	}
}
fuchsia_fuzzer_component("syslog-fuzzer-component") {
	component_name = "syslog-fuzzer"
	manifest = "meta/syslog-fuzzer.cml"
	deps = [
		":syslog-fuzzer",
	]
}
fuchsia_fuzzer_package("syslog-fuzzers") {
	package_name = "syslog-fuzzers-gn"
	package_target_name = "syslog-fuzzers_package"
	cpp_fuzzer_components = [
		":syslog-fuzzer-component",
	]
	visibility = [
		":*",
		"//src/devices:*",
	]
}`,
		},
		{
			name: "Rust fuzzer, packaged helper binary, and package options",
			bazel: `
rustc_fuzzer(
    name = "bind_rules_bytecode_fuzzer",
    srcs = ["src/fuzzer/bytecode_fuzzer.rs"],
    crate_root = "src/fuzzer/bytecode_fuzzer.rs",
    edition = "2024",
    exec_properties = RBE_USE_LARGE_WORKER,
    proc_macro_deps = ["//src/lib/fuzzing/rust:fuzz"],
    rustfunction = "custom_entry",
    tags = [
        "assert_no_deps=//src/foo:forbidden",
        "exclude_toolchain_tags=asan",
    ],
    deps = [
        ":lib",
        "//third_party/rust_crates/vendor:arbitrary",
    ],
)

fx_cc_binary(
    name = "helper_tool",
    testonly = True,
    srcs = ["helper.cc"],
)

fx_packaged_binary(
    name = "helper_tool_packaged",
    testonly = True,
    binary = ":helper_tool",
    binary_name = "helper_tool",
)

fuzzer_component(
    name = "bind-fuzzer-component",
    check_includes = False,
    manifest = "meta/bind_rules_bytecode_fuzzer.cml",
    test_type = "system",
    deps = [
        ":bind_rules_bytecode_fuzzer",
        ":helper_tool_packaged",
    ],
)

fuzzer_package(
    name = "bind-fuzzers-pkg",
    package_name = "bind-fuzzers",
    build_only = True,
    components = [":extra-component"],
    max_log_severity = "FATAL",
    min_log_severity = "WARN",
    parallel = 2,
    resources = [":corpus"],
    rust_fuzzer_components = [":bind-fuzzer-component"],
    subpackages = ["//src/foo:subpkg"],
    target_compatible_with = ["@platforms//os:fuchsia"],
    validate_elf_binaries = False,
    validate_structured_config = True,
)
`,
			wantGN: `rustc_fuzzer("bind_rules_bytecode_fuzzer") {
	sources = [
		"src/fuzzer/bytecode_fuzzer.rs",
	]
	source_root = "src/fuzzer/bytecode_fuzzer.rs"
	edition = "2024"
	_concurrent_jobs = concurrent_jobs.rust_highmem
	configs += _concurrent_jobs.configs
	forward_variables_from(_concurrent_jobs.vars, "*")
	proc_macro_deps = [
		"//src/lib/fuzzing/rust:fuzz",
	]
	rustfunction = "custom_entry"
	assert_no_deps = [
		"//src/foo:forbidden",
	]
	exclude_toolchain_tags = [
		"asan",
	]
	deps = [
		":lib",
		"//third_party/rust_crates:arbitrary",
	]
}
executable("helper_tool") {
	testonly = true
	sources = [
		"helper.cc",
	]
}
fuchsia_fuzzer_component("bind-fuzzer-component") {
	check_includes = false
	manifest = "meta/bind_rules_bytecode_fuzzer.cml"
	test_type = "system"
	deps = [
		":bind_rules_bytecode_fuzzer",
		":helper_tool",
	]
}
if (is_fuchsia) {
	fuchsia_fuzzer_package("bind-fuzzers-pkg") {
		package_name = "bind-fuzzers-gn"
		package_target_name = "bind-fuzzers_package"
		rust_fuzzer_components = [
			":bind-fuzzer-component",
		]
		deps = [
			":extra-component",
			":corpus",
		]
		subpackages = [
			"//src/foo:subpkg",
		]
		disable_elf_binaries_checks = true
		validate_structured_config = true
		test_specs = {
			build_only = true
			log_settings = {
				max_severity = "FATAL"
				min_severity = "WARN"
			}
			parallel = 2
		}
	}
}`,
		},
		{
			name: "fuzzer_package environments",
			bazel: `
fuzzer_package(
    name = "env-fuzzers",
    cpp_fuzzer_components = [":comp"],
    environments = ["//build/testing/environments:aemu_env"],
)
`,
			wantGN: `fuchsia_fuzzer_package("env-fuzzers") {
	package_name = "env-fuzzers-gn"
	package_target_name = "env-fuzzers_package"
	cpp_fuzzer_components = [
		":comp",
	]
	test_specs = {
		environments = [
			aemu_env,
		]
	}
}`,
		},
		{
			name: "cc_fuzzer rejects testonly False",
			bazel: `
cc_fuzzer(
    name = "bad",
    testonly = False,
    srcs = ["fuzz.cc"],
)
`,
			wantErr: "cc_fuzzer targets are always testonly",
		},
		{
			name: "rustc_fuzzer rejects testonly False",
			bazel: `
rustc_fuzzer(
    name = "bad",
    testonly = False,
    srcs = ["fuzz.rs"],
)
`,
			wantErr: "rustc_fuzzer targets are always testonly",
		},
		{
			name: "fuzzer_component missing manifest",
			bazel: `
fuzzer_component(
    name = "bad-comp",
    deps = [":fuzzer"],
)
`,
			wantErr: "missing `manifest` attribute in fuzzer_component",
		},
		{
			name: "fuzzer_component rejects testonly False",
			bazel: `
fuzzer_component(
    name = "bad-comp",
    testonly = False,
    manifest = "meta/bad.cml",
    deps = [":fuzzer"],
)
`,
			wantErr: "fuzzer_component targets are always testonly",
		},
		{
			name: "fuzzer_package requires fuzzer components",
			bazel: `
fuzzer_package(
    name = "empty-fuzzers",
)
`,
			wantErr: "must specify at least one component in cpp_fuzzer_components or rust_fuzzer_components",
		},
		{
			name: "fuzzer_package rejects unsupported attribute",
			bazel: `
fuzzer_package(
    name = "bad-pkg",
    cpp_fuzzer_components = [":comp"],
    tools = [":tool"],
)
`,
			wantErr: `bazel2gn doesn't support attribute "tools" of fuzzer_package`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := bazel2gn.ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			gotLines, err := bazel2gn.FileToGN(f)
			if tc.wantErr != "" {
				if err == nil {
					t.Fatalf("FileToGN succeeded unexpectedly with:\n%s\nwant error containing %q", strings.Join(gotLines, "\n"), tc.wantErr)
				}
				if !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("FileToGN error = %q, want substring %q", err.Error(), tc.wantErr)
				}
				return
			}
			if err != nil {
				t.Fatalf("FileToGN failed unexpectedly: %v", err)
			}
			got := strings.Join(gotLines, "\n")
			if diff := cmp.Diff(tc.wantGN, got); diff != "" {
				t.Errorf("FileToGN diff (-want +got):\n%s", diff)
			}
		})
	}
}
