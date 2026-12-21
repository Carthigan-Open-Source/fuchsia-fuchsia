// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	_ "embed"
	"encoding/json"
	"fmt"
	"maps"
	"regexp"

	"go.starlark.net/syntax"
)

// indentPrefix is the string value used to indent a line by one level.
//
// NOTE: This prefix is only used by the internal representation of this package.
// The final output is formatted by `gn format`.
const indentPrefix = "\t"

// clearAnnotation is a comment annotation that indicates the assignment is an explicit clear.
const clearAnnotation = "# @bazel2gn:clear"

// skipAnnotation is a comment annotation that indicates the statement should be skipped.
const skipAnnotation = "# @bazel2gn:skip"

// noGNEquivalent is the value in bazelRuleToGNTemplate for Bazel rules that
// have no GN counterpart, so bazel2gn skips them instead of failing.
const noGNEquivalent = "__NO_GN_EQUIVALENT__"

// pathOverwriteAnnotationPrefix is a comment annotation prefix that indicates a path should be
// overwritten in GN. In this case bazel2gn will ignore the value set in the BUILD.bazel file
// and use the value specified in the annotation in the BUILD.gn file instead. The value specified
// in the annotation will be wrapped in double quotes.
const pathOverwriteAnnotationPrefix = "# @bazel2gn:path_overwrite:"

// rawOverwriteAnnotationPrefix is a comment annotation prefix that indicates a value should be
// overwritten with a raw GN expression.
const rawOverwriteAnnotationPrefix = "# @bazel2gn:raw_overwrite:"

// rawAttributeAnnotationPrefix is a comment annotation prefix that indicates a
// raw GN attribute or statement should be emitted inside the annotated target.
const rawAttributeAnnotationPrefix = "# @bazel2gn:raw_attribute:"

// valueOverwriteAnnotationPrefix is a comment annotation prefix that indicates a value of a
// dictionary entry should be overwritten in GN. In this case bazel2gn will ignore the value set
// in the BUILD.bazel file and use the value specified in the annotation in the BUILD.gn file
// instead.
const valueOverwriteAnnotationPrefix = "# @bazel2gn:value_overwrite:"

// transformerAnnotationPrefix is a comment annotation prefix that indicates a transformer
// should be applied to the next statement.
const transformerAnnotationPrefix = "# @bazel2gn:transformer="

// transformerAnnotationNames maps from transformer annotation names to the transformer functions.
var transformerAnnotationNames = map[string]transformer{
	"visibility":   bazelVisibilityToGN,
	"deps":         bazelDepToGN,
	"configs":      bazelCOptToGNConfig,
	"file_paths":   bazelFilePathsToGN,
	"expectations": bazelExpectationsToGN,
}

// bazelRuleToGNTemplate maps from Bazel rule names to GN template names. They can
// be the same if Bazel and GN shared the same template name.
//
// This map is also used to check known Bazel rules that can be converted to GN.
// i.e. Bazel rules not found in this map is not supported by bazel2gn yet.
var bazelRuleToGNTemplate = map[string]string{
	// Bazel primitives
	"alias": "group",

	// Go
	"go_binary":       "go_binary",
	"go_library":      "go_library",
	"go_test":         "go_test",
	"golden_go_proto": "golden_go_proto",

	// Python
	"py_library":         "python_library",
	"py_binary":          "python_binary",
	"python_c_extension": "python_c_extension",

	// Rust
	"fuchsia_rust_dso":     "fuchsia_rust_dso",
	"rust_binary":          "rustc_binary",
	"rust_library":         "rustc_library",
	"rust_static_library":  "rustc_staticlib",
	"rustc_binary":         "rustc_binary",
	"rustc_cdylib":         "rustc_cdylib",
	"rustc_dylib":          "rustc_dylib",
	"rustc_library":        "rustc_library",
	"rustc_proc_macro":     "rustc_macro",
	"rustc_staticlib":      "rustc_staticlib",
	"rustc_test":           "rustc_test",
	"rust_proc_macro":      "rustc_macro",
	"rust_proto_library":   "rust_proto_library",
	"rustc_bindgen_golden": "rustc_bindgen_golden",

	// C++
	"cc_library":            "static_library",
	"cc_binary":             "executable",
	"fuchsia_cc_dso":        "fuchsia_cc_dso",
	"fx_cc_binary":          "executable",
	"fx_cc_library_headers": "library_headers",
	"fx_cc_library":         "static_library",
	"fx_cc_shared_library":  "shared_library",
	"fx_cc_test_binary":     "cc_test_executable",

	// Vulkan C++ wrapper templates
	"vulkan_executable": "vulkan_executable",
	"vulkan_test":       "vulkan_test",

	// Starnix Linux C++ executables, packaged as Fuchsia package resources.
	"starnix_linux_executable": "starnix_linux_executable",

	// Link stubs of shared libraries that are not built from source.
	ccLinkStubFromIfsFileRule: "ifs_shared_library",

	// C++ Zircon
	"fx_cc_shared_library_zx": "zx_library", // With `sdk="shared"` and `sdk_publishable` not specified.
	"fx_cc_source_library_zx": "zx_library", // With `sdk="source"` and `sdk_publishable` not specified.
	"fx_cc_static_library_zx": "zx_library", // With `sdk="static"` and `sdk_publishable` not specified.
	"hwreg_asm_header":        "hwreg_asm_header",

	// FIDL
	"fidl_library":        "fidl",
	"fostr_fidl":          "fostr_fidl",
	"measure_tape":        "measure_tape",
	"zither_fidl_library": "fidl",

	// AIDL
	"aidl":      "aidl",
	"aidl_cpp":  "aidl_cpp",
	"aidl_ndk":  "aidl_ndk",
	"aidl_rust": "aidl_rust",

	// Drivers
	"bind_library":      "bind_library",
	"board_dml_outputs": "fuchsia_board_dml",
	"deprecated_do_not_use_legacy_dfv1_cc_driver":        "fuchsia_cc_driver",
	"deprecated_do_not_use_legacy_dfv1_driver_component": "fuchsia_driver_component",
	"cc_driver":               "fuchsia_cc_driver",
	"dml_constants_library":   "dml_constants_library",
	"dml_outputs":             "fuchsia_driver_dml",
	"dml_parsed":              "dml_parsed",
	"dml_parser_cc_library":   "fuchsia_driver_dml_cpp_parser",
	"dml_parser_rust_library": "fuchsia_driver_dml_rust_parser",
	"driver_bind_bytecode":    "driver_bind_rules",
	"driver_component":        "fuchsia_driver_component",
	"rust_driver":             "fuchsia_rust_driver",

	// Devicetree
	"devicetree":          "devicetree",
	"devicetree_fragment": "devicetree_fragment",
	"devicetree_visitor":  "devicetree_visitor",
	"dtb":                 "dtb",

	// Fuzzing
	"cc_fuzzer":        "cpp_fuzzer",
	"fuzzer_component": "fuchsia_fuzzer_component",
	"fuzzer_package":   "fuchsia_fuzzer_package",
	"rustc_fuzzer":     "rustc_fuzzer",

	// Components
	"cmc_merge":                                 "cmc_merge",
	"expect_includes":                           "expect_includes",
	"fuchsia_structured_config_cpp_elf_lib":     "fuchsia_structured_config_cpp_elf_lib",
	"fuchsia_structured_config_rust_lib":        "fuchsia_structured_config_rust_lib",
	"fx_compiled_manifest":                      "cm",
	"fx_component":                              "fuchsia_component",
	"fx_component_manifest":                     "fuchsia_component_manifest",
	"fx_component_manifest_with_expectations":   "fuchsia_component_manifest_with_expectations",
	"fx_expectations":                           "fuchsia_expectations",
	"fx_generated_expectations":                 "generated_expectations_file",
	internalFxTestComponentRule:                 "fuchsia_test_component",
	internalFxTestComponentWithExpectationsRule: "fuchsia_test_component_with_expectations",

	// Host tools
	"cc_binary_host_tool":    "executable",
	"ffx_plugin":             "ffx_plugin",
	"go_binary_host_tool":    "go_binary",
	"rustc_binary_host_tool": "rustc_binary",

	// ICU and internationalization
	"icu_executable":          "icu_executable",
	"icu_fuchsia_component":   "icu_fuchsia_component",
	"icu_fuchsia_package":     "icu_fuchsia_package",
	"icu_group":               "icu_group",
	"icu_renamed_binary":      "icu_renamed_binary",
	"icu_resource":            "icu_resource",
	"icu_rustc_binary":        "icu_rustc_binary",
	"icu_rustc_library":       "icu_rustc_library",
	"icu_rustc_staticlib":     "icu_rustc_staticlib",
	"icu_source_set":          "icu_source_set",
	"intl_strings":            "intl_strings",
	"third_party_icu_headers": "third_party_icu_headers",

	// IDK
	"idk_cc_shared_library":      "sdk_shared_library",
	"idk_cc_shared_library_zx":   "zx_library", // With `sdk="shared"` and `sdk_publishable = "partner"`.
	"idk_cc_source_library":      "sdk_source_set",
	"idk_cc_source_library_zx":   "zx_library", // With `sdk="source"` and `sdk_publishable = "partner"`.
	"idk_cc_static_library":      "sdk_static_library",
	"idk_cc_static_library_zx":   "zx_library", // With `sdk="static"` and `sdk_publishable = "partner"`.
	"idk_cc_binary_host_tool":    "sdk_executable_host_tool",
	"idk_go_binary_host_tool":    "sdk_go_binary_host_tool",
	"idk_rustc_binary_host_tool": "sdk_rustc_binary_host_tool",

	// Other
	"compiled_action":                     "compiled_action",
	copyFileRule:                          "copy",
	"fidlgentest_go_test":                 "fidlgentest_go_test",
	"fuchsia_package_resource":            "resource",
	"fuchsia_package_resource_collection": "group",
	"fuchsia_package_resource_group":      "resource_group",
	"genrule":                             "action",
	"linux_resource":                      "linux_resource",
	"metrics_registry":                    "metrics_registry",
	"package":                             "package",
	"power_config":                        "power_config",
	"resource":                            "resource",
	"resource_group":                      "resource_group",
	"resource_tree":                       "resource_tree",
	sanitizerExtraOptionsRule:             "sanitizer_extra_options",
	"stamp_group":                         "group",

	// `exports_files()` is a concept specific to Bazel, so there is no need to convert it.
	"exports_files": noGNEquivalent,

	// Bazel-only Fuchsia component, package, and test rules. Any GN wrapper
	// targets (such as `bazel_fuchsia_package()` or `bazel_test_suite()`) are
	// maintained by hand above the bazel2gn sentinel in BUILD.gn.
	"cml_shard":                           noGNEquivalent,
	"fx_bootfs_files_package":             noGNEquivalent,
	"fx_bootfs_test":                      noGNEquivalent,
	"fx_package":                          noGNEquivalent,
	"fx_packaged_binary":                  noGNEquivalent,
	"fx_runner_shard":                     noGNEquivalent,
	"fx_test":                             noGNEquivalent,
	"fx_test_component":                   noGNEquivalent,
	"fx_test_component_with_expectations": noGNEquivalent,
	"fx_unittest_component":               noGNEquivalent,
	"test_suite":                          noGNEquivalent,

	// A package released in CTF keeps a GN copy until the CTF release is
	// built with Bazel, see `ctfFxPackageToGN()`.
	"ctf_fx_package": "ctf_fuchsia_package",

	// Skylib's `write_file()` writes a file at build time, like GN's
	// `generated_file()`, see `writeFileToGN()`.
	"write_file": "generated_file",

	// `gzip()` from //build/tools/gzip:gzip.bzl compresses a file at build
	// time, like the GN `gzip()` from //build/tools/gzip/gzip.gni, see
	// `gzipToGN()`.
	"gzip": "gzip",

	// Tests of a library run in both build systems while the library has
	// users in both, so these test rules get a GN copy. See
	// https://fuchsia.dev/fuchsia-src/development/build/bazel_concepts/tests#tests-in-both-build-systems
	//
	// The GN copy of an `fx_unittest_package()` gets a different package name,
	// see `fxUnittestPackageToGN()`.
	"fx_unittest_package": "fuchsia_unittest_package",
	"host_go_test":        "go_test",
	"host_rustc_test":     "rustc_test",
	hostTestDataFilesRule: "host_test_data",
	hostTestDataMapRule:   "host_test_data",

	// `wrap_host_rust_test()` wraps an existing `rustc_test()`, which bazel2gn
	// translates to a GN `rustc_test()` that already runs as a host test.
	"wrap_host_rust_test": noGNEquivalent,

	// `fidl_curry_library()` is a Bazel-only VX FIDL codegen and Lean proof macro.
	"fidl_curry_library": noGNEquivalent,

	// TODO(https://fxbug.dev/574121341): Translate these host test rules too.
	// Until then, keep hand-written GN copies of these tests above the
	// sentinel.
	"host_cc_test":   noGNEquivalent,
	"host_py_test":   noGNEquivalent,
	"host_shac_test": noGNEquivalent,
	"host_test":      noGNEquivalent,

	// Bind rules tests run only in Bazel, through `bazel_test_suite()`.
	"driver_bind_bytecode_test": noGNEquivalent,

	// Runtime data and wrappers for Bazel host tests, so they are only consumed
	// by host test rules.
	"host_test_data_product_bundle": noGNEquivalent,
	"emulator_go_test":              noGNEquivalent,

	// Mobly E2E tests are leaf targets that run only in Bazel, through
	// `bazel_test_suite()`.
	"python_mobly_test": noGNEquivalent,

	// `ffx_tool` and `idk_ffx_tool` targets are Bazel-only and reach GN via
	// handwritten `bazel_ffx_tool()` / `bazel_host_tool()` wrappers when needed.
	"ffx_tool":     noGNEquivalent,
	"idk_ffx_tool": noGNEquivalent,

	// `py_data_package` stages Python `importlib.resources` packages in Bazel;
	// dual-built GN `python_library()` targets set `data_package_name` and
	// `data_sources` via `# @bazel2gn:raw_attribute:`.
	// `py_zipapp_binary` targets are Bazel-only and reach GN via handwritten
	// `bazel_py_host_tool()` wrappers.
	"py_data_package":  noGNEquivalent,
	"py_zipapp_binary": noGNEquivalent,
}

// attrsToOmitByRules stores a mapping from known Bazel rules to attributes to
// omit when converting them to GN.
var attrsToOmitByRules = map[string]map[string]bool{
	"go_library": {
		// In GN we default cgo to true when compiling Go code, and explicitly disable
		// it in very few places. However, in Bazel, cgo defaults to false, and
		// require users to explicitly set when C sources are included.
		"cgo": true,

		// go_library.gni doesn't allow overwriting `importpath`, and forces it to be the same as the
		// directory path from FUCHSIA_DIR. This limits our ability to define multiple go_libraries in
		// the same BUILD file. go_library.gni gets around this with `source_dir`, which does not
		// exist in Bazel. So we omit syncing this attribute and let GN infer it, which handles nested
		// directories correctly. In GN we omit `importpath` for almost all non-third-party go_libraries
		// anyways.
		//
		// This is safe to do because incorrectly configured importpath would cause Go compilation to
		// fail, so we will be alerted when importpaths are wrong in Bazel.
		"importpath": true,
	},
	"genrule": {
		// bazel2gn ignores the `tools` attribute of genrule, and tries to parse it out of the `cmd`
		// attribute. It is the caller's responsibility to ensure that the `cmd` attribute contains
		// the correct tools. Also note since `genrule` is converted to `action` in GN, the `cmd`
		// attribute is converted to `script` and `args` in GN, so only one `tool` is supported.
		"tools": true,
	},
	// TODO(https://fxbug.dev/457605523): Support `includes` conversion to `configs` in GN.
	// Currently the only use case is to set `includes = ["../.."]`, which is covered by
	// `"//build/config:default_include_dirs"` in GN.
	"cc_library":               {"includes": true},
	"devicetree_visitor":       {"includes": true},
	"fx_cc_library":            {"includes": true},
	"fx_cc_shared_library":     {"includes": true},
	"icu_source_set":           {"includes": true, "alwayslink": true},
	"idk_cc_source_library":    {"includes": true},
	"idk_cc_shared_library":    {"version_script": true},
	"idk_cc_shared_library_zx": {"version_script": true},
	// We do not need to include the "stamp" destination in GN because it is implicitly created by
	// the rule.
	"stamp_group": {"stamp": true},
	// The Bazel test target attribute `size` is not supported in GN.
	"go_test":    {"size": true},
	"rustc_test": {"size": true},
	// `proto_deps` lists imported .proto files so the Bazel code generator can run
	// sandboxed. The GN rust_proto_library() template discovers imports through a
	// depfile instead.
	"rust_proto_library": {"proto_deps": true},
	// `binary_name` names the inner Bazel test binary that the host test
	// wraps, and `test_label` overrides the label reported in Bazel's
	// tests.json. GN has no such wrapper or label override.
	"host_go_test":    {"size": true, "binary_name": true},
	"host_rustc_test": {"size": true, "binary_name": true, "test_label": true},
	// `required_package_components` is checked by Bazel `fx_package()` only. In
	// GN, packages get these components through regular dependencies instead.
	"expect_includes": {"required_package_components": true},
	// `includes` lists `.cml` or `.json5` inputs needed in the Bazel action
	// sandbox. GN discovers includes via depfiles instead, and the GN templates
	// do not accept `includes`.
	"deprecated_do_not_use_legacy_dfv1_driver_component": {"includes": true},
	"dml_outputs":                             {"includes": true},
	"driver_component":                        {"includes": true},
	"fuzzer_component":                        {"includes": true, "testonly": true},
	"fx_component_manifest":                   {"includes": true},
	"fx_component_manifest_with_expectations": {"includes": true},
	"fx_compiled_manifest":                    {"includes": true},
	"fx_expectations":                         {"includes": true},
	"icu_fuchsia_component":                   {"includes": true},
	// `ccLinkStubFromIfsFileOutputName()` requires `system_provided = True`,
	// which GN `ifs_shared_library()` implies, and converts `stub_name` to GN
	// `output_name`.
	ccLinkStubFromIfsFileRule: {"stub_name": true, "system_provided": true},
	// `fx_cc_test_binary()` is always testonly, so `extraGnExpressionByRules`
	// always sets `testonly = true` on the GN `cc_test_executable()` instead.
	// (`callExprToGN()` rejects non-`True` values.)
	"fx_cc_test_binary": {"testonly": true},
	// GN fuzzer templates and `vulkan_test()` always set `testonly = true` internally.
	"cc_fuzzer":    {"testonly": true},
	"rustc_fuzzer": {"testonly": true},
	"vulkan_test":  {"testonly": true},
	// `hdrs` lists `.dtsi` and header inputs needed in the Bazel action sandbox.
	// GN discovers includes via depfiles instead, and `dtb()`, `devicetree()`,
	// and `devicetree_fragment()` do not accept `public`.
	"devicetree":          {"hdrs": true},
	"devicetree_fragment": {"hdrs": true},
	"dtb":                 {"hdrs": true},
	// `board_dml_outputs()` lists extra `.cml` shards in `includes` for the
	// Bazel action sandbox; GN discovers includes via depfiles instead.
	"board_dml_outputs": {"includes": true},
	// `dml_constants_library()` lists transitively included `.dml` shards in
	// `includes` for the Bazel action sandbox; GN discovers transitive `.dml`
	// includes via depfiles instead.
	"dml_constants_library": {"includes": true},
	// AIDL GN templates automatically read `<base>/.hash` when `version` is
	// defined and rely on depfiles for `include_bases`, so they do not accept
	// `hash_files` or `include_files`, whereas Bazel requires explicit input
	// file declarations.
	"aidl":      {"hash_files": true, "include_files": true},
	"aidl_cpp":  {"hash_files": true, "include_files": true},
	"aidl_ndk":  {"hash_files": true, "include_files": true},
	"aidl_rust": {"hash_files": true, "include_files": true},
	// `allow_symlink` controls whether Bazel symlinks vs. copies the file, and
	// `is_executable = False` is the default (`validateCopyFile()` rejects
	// non-`False` values because GN `copy()` does not `chmod +x`).
	copyFileRule: {"allow_symlink": true, "is_executable": true},
}

// fxCcSharedLibUnsupportedAttrs lists attributes on `fx_cc_shared_library()`
// and `fx_cc_shared_library_zx()` that have no GN `shared_library()` /
// `zx_library()` equivalent (linker script inputs, Bazel-to-GN export target
// generation, or a Bazel configuration transition).
var fxCcSharedLibUnsupportedAttrs = map[string]bool{
	"additional_linker_inputs": true,
	"allow_use_in_gn":          true,
	"transitive_features":      true,
}

// unsupportedAttrsByRules lists attributes that bazel2gn can't translate yet.
// Dropping them would give the GN copy of a test different behavior, so
// bazel2gn fails instead and the test needs `# @bazel2gn:skip`.
var unsupportedAttrsByRules = map[string]map[string]bool{
	"fx_cc_shared_library":    fxCcSharedLibUnsupportedAttrs,
	"fx_cc_shared_library_zx": fxCcSharedLibUnsupportedAttrs,
	// GN `python_binary()` stages its own sources at the top level of the
	// archive and doesn't support `imports` (unlike `python_library()`).
	"py_binary":    {"imports": true},
	"host_go_test": {"data": true},
	// `additional_linker_inputs` has no GN `devicetree_visitor()` equivalent,
	// and GN `devicetree_visitor()` only accepts `defines` (not `local_defines`).
	"devicetree_visitor": {"additional_linker_inputs": true, "local_defines": true},
	// GN `hwreg_asm_header()` forwards unknown parameters to `executable()`,
	// which does not have equivalents for these Bazel-only C++ flags or linker
	// inputs, and has no `configs` default (so `configs +=` / `configs -=` fail
	// `gn gen`). GN `hwreg_asm_header()` also needs its host tool and
	// default-toolchain action in every toolchain, so wrapping it in `if (...)`
	// via `target_compatible_with` breaks `gn gen`.
	"hwreg_asm_header": {
		"additional_compiler_inputs": true,
		"additional_linker_inputs":   true,
		"build_flags":                true,
		"conlyopts":                  true,
		"copts":                      true,
		"cxxopts":                    true,
		"disable_build_flags":        true,
		"features":                   true,
		"linkstatic":                 true,
		"target_compatible_with":     true,
		"transitive_features":        true,
	},
	"aidl": {
		"aidl_gen":                true,
		"aidl_wrapper":            true,
		"aidl_rust_glue":          true,
		"persistable_bundle_aidl": true,
		"cc_runtime_deps":         true,
		"rust_runtime_deps":       true,
	},
	"aidl_cpp": {
		"aidl_gen":                true,
		"aidl_wrapper":            true,
		"persistable_bundle_aidl": true,
		"runtime_deps":            true,
	},
	"aidl_ndk": {
		"aidl_gen":                true,
		"aidl_wrapper":            true,
		"persistable_bundle_aidl": true,
		"runtime_deps":            true,
	},
	"aidl_rust": {
		"aidl_gen":                true,
		"aidl_wrapper":            true,
		"aidl_rust_glue":          true,
		"persistable_bundle_aidl": true,
		"runtime_deps":            true,
	},
	// GN `sanitizer_extra_options()` has no equivalent for Bazel's `features`.
	sanitizerExtraOptionsRule: {
		"features": true,
	},
	// GN `starnix_linux_executable()` defines its resource in every toolchain
	// and its binary in the Linux toolchain, so wrapping it in `if (...)` via
	// `target_compatible_with` breaks `gn gen`.
	"starnix_linux_executable": {"target_compatible_with": true},
}

// implicitConditionsByRules maps Bazel rules that are only compatible with
// some platforms, without setting `target_compatible_with` explicitly, to the
// GN condition that the generated target is wrapped in.
var implicitConditionsByRules = map[string]string{
	// GN's `go_test()` asserts that `args` and `timeout` are only set on host.
	"host_go_test":    "is_host",
	"host_rustc_test": "is_host",
	// `rustc_binary_host_tool()` defaults `target_compatible_with` to
	// `HOST_OS_CONSTRAINTS` and is host-only.
	"rustc_binary_host_tool": "is_host",
	// GN's `python_c_extension()` uses `//build/config/python`, which asserts
	// `is_host && is_linux`.
	"python_c_extension": "is_host && is_linux",
}

// Common Bazel attributes that use different names in GN.
var commonAttrMap = map[string]string{
	"aspect_hints":    "deps",
	"srcs":            "sources",
	"hdrs":            "public",
	generatedDepsAttr: "deps",
}

var aliasAttrMap = map[string]string{
	"actual": "public_deps",
}

// ccLinkStubFromIfsFileAttrMap maps from attribute names in Bazel
// `cc_link_stub_from_ifs_file()` to GN `ifs_shared_library()` parameter names.
// Like in `cc_import()`, Bazel `deps` propagate to dependents, which GN
// `public_deps` do. GN `deps` only list what the `.ifs` file is generated from.
var ccLinkStubFromIfsFileAttrMap = map[string]string{
	"deps":     "public_deps",
	"ifs_file": "abi",
}

// ccCommonAttrMap maps from attribute names common in Bazel CC rules to GN parameter names.
// This map only includes attributes that have different names in Bazel and GN.
var ccCommonAttrMap = map[string]string{
	"copts": "configs", // Strings are converted to configs by `bazelCOptToGNConfig()`.
	"data":  "data_deps",
}

// ccBinAttrMap maps from attribute names in Bazel CC binary rules to GN parameter names.
// Unlike `cc_library` (where Bazel's `linkopts` and `includes` propagate publicly to dependents
// while GN's `ldflags` and `include_dirs` do not), binary targets have no downstream linkers or
// C++ compilation dependents, so `linkopts` maps directly to `ldflags` and `includes` maps
// directly to `include_dirs`.
var ccBinAttrMap = mustMergeMaps(ccCommonAttrMap, map[string]string{
	"includes": "include_dirs",
	"linkopts": "ldflags",
})

// ccLibAttrMap maps from attribute names in Bazel CC library rules to GN parameter names.
// This map only includes attributes that have different names in Bazel and GN.
var ccLibAttrMap = mustMergeMaps(ccCommonAttrMap, map[string]string{
	"deps":                "public_deps",
	"implementation_deps": "deps",
})

// buildFlagsAttrMap maps the `build_flags()` attributes of the `fx_cc_*()`
// macros to GN parameter names. Bazel `build_flags()` targets use the same labels
// as their GN `config()` counterparts, so the labels are kept as-is.
//
// `build_flags` is converted to `configs +=` and `disable_build_flags` to
// `configs -=`, see `bazelAttrToGNAssignmentOps`.
var buildFlagsAttrMap = map[string]string{
	"build_flags":         "configs",
	"disable_build_flags": "configs",
}

// fxCcBinaryAttrMap maps from attribute names in `fx_cc_binary()` to GN parameter names.
// This map only includes attributes that have different names in Bazel and GN.
var fxCcBinaryAttrMap = mustMergeMaps(mustMergeMaps(ccBinAttrMap, buildFlagsAttrMap), map[string]string{
	// `gn_output_name` only exists on `fx_cc_binary()` / `fx_cc_test_binary()` to
	// set the GN `output_name`; Bazel ignores it.
	"gn_output_name": "output_name",
})

// starnixLinuxExecutableAttrMap maps from attribute names in
// `starnix_linux_executable()` to GN `starnix_linux_executable()` parameter
// names. It is the same as `fxCcBinaryAttrMap`, except that:
//   - There is no `gn_output_name`: both the Bazel macro and the GN template use
//     `output_name`.
//   - `disable_build_flags` maps to `remove_configs`, which the GN template only
//     removes from its Linux executable. The template is also evaluated in the
//     Fuchsia toolchain, whose default configs lack Linux-only configs (such as
//     `//build/config/linux:default-pie`), so `configs -=` would fail there.
//
// `build_flags` becomes `configs +=`, which the GN template's `set_defaults()`
// supports.
var starnixLinuxExecutableAttrMap = mustMergeMaps(ccBinAttrMap, map[string]string{
	"build_flags":         "configs",
	"disable_build_flags": "remove_configs",
})

// hwregAsmHeaderAttrMap maps from attribute names in `hwreg_asm_header()` to GN
// parameter names. Unlike `fx_cc_binary()`, `hwreg_asm_header()` uses `output_name`
// directly (matching GN) rather than `gn_output_name`, and does not support
// `build_flags` / `disable_build_flags` (GN `hwreg_asm_header()` has no `configs` default).
var hwregAsmHeaderAttrMap = ccBinAttrMap

// platformDepsAttrMap maps conditional platform dependency attributes used by
// IDK rules and `fx_cc_*_zx()` macros to GN parameters.
var platformDepsAttrMap = map[string]string{
	// This renames the variables, but they must be made a `+=` inside a
	// conditional block in `attrAssignmentToGN()`. The default
	// platform-independent variable must be specified before these variables
	// in the `BUILD.bazel` file. This may require using
	// `# buildifier: leave-alone` above the macro.
	"fuchsia_deps":                "public_deps",
	"fuchsia_implementation_deps": "deps",
	"non_fuchsia_deps":            "public_deps",
}

// fxCcLibAttrMap maps from attribute names in `fx_cc_library()` to GN parameter names.
// This map only includes attributes that have different names in Bazel and GN.
var fxCcLibAttrMap = mustMergeMaps(ccLibAttrMap, buildFlagsAttrMap)

// fxCcZxAttrMap maps from attribute names in `fx_cc_*_zx()` macros to GN `zx_library()`
// parameter names.
var fxCcZxAttrMap = mustMergeMaps(fxCcLibAttrMap, platformDepsAttrMap)

// fxCcSharedLibAttrMap maps from attribute names in `fx_cc_shared_library()`
// to GN `shared_library()` parameter names. This map only includes attributes
// that have different names in Bazel and GN.
//
// Like `fx_cc_library()`, `deps` are public (`public_deps` in GN) and
// `implementation_deps` are private (`deps` in GN). `user_link_flags` applies
// only to linking the `.so` (and does not propagate to dependents), so it maps
// directly to GN `ldflags`.
//
// `shared_lib_name` is converted to `output_name`, `output_extension`, and
// `output_prefix_override` by `fxCcSharedLibraryOutputNameToGN()`.
var fxCcSharedLibAttrMap = mustMergeMaps(fxCcLibAttrMap, map[string]string{
	"user_link_flags": "ldflags",
})

// fxCcSharedLibZxAttrMap maps from attribute names in `fx_cc_shared_library_zx()`
// to GN `zx_library()` parameter names.
var fxCcSharedLibZxAttrMap = mustMergeMaps(fxCcSharedLibAttrMap, platformDepsAttrMap)

// rustCommonAttrMap maps from attribute names common in Bazel Rust rules to GN parameter names.
// This map only includes attributes that have different names in Bazel and GN.
var rustCommonAttrMap = map[string]string{
	"compile_data":         "inputs",
	"data":                 "non_rust_deps",
	"crate_features":       "features",
	"gn_disable_rustdoc":   "disable_rustdoc",
	"gn_quiet_clippy":      "quiet_clippy",
	"with_host_unit_tests": "with_unit_tests",
	"rustc_flags":          "rustflags",
	"crate_root":           "source_root",
	"rustc_env":            "rustenv",
	// The `build_flags` attribute on `rustc_*()` targets lists `build_flags()`
	// target labels, which use the same labels as their corresponding GN
	// `config()` targets (converted to `configs += [...]` in GN; note that
	// `build_flags()` definitions themselves are hand-ported rather than
	// converted by bazel2gn).
	"build_flags": "configs",
}

// rustBinAttrMap maps from attribute name in Bazel Rust binary and test rules to GN parameter names.
// This map only includes attributes that have different names in Bazel and GN.
var rustBinAttrMap = mustMergeMaps(rustCommonAttrMap, map[string]string{
	"binary_name": "output_name",
	"crate_name":  "output_name",
})

// icuRustLibAttrMap maps attribute names in Bazel `icu_rustc_library()` to GN
// `icu_rustc_library()` parameter names.
var icuRustLibAttrMap = mustMergeMaps(rustCommonAttrMap, map[string]string{
	"icu_link_deps": "icu_non_rust_deps",
})

// icuRustStaticlibAttrMap maps attribute names in Bazel `icu_rustc_staticlib()`
// to GN `icu_rustc_staticlib()` parameter names. GN `icu_rustc_staticlib()`
// flavors internal subtarget names using `name` (or `output_name`), not
// `crate_name`.
var icuRustStaticlibAttrMap = mustMergeMaps(icuRustLibAttrMap, map[string]string{
	"crate_name": "name",
})

// icuRustBinAttrMap maps attribute names in Bazel `icu_rustc_binary()` to GN
// `icu_rustc_binary()` parameter names. Unlike `rustBinAttrMap`, `crate_name`
// stays `crate_name`: `output_name` is the only naming attribute on both sides
// (Bazel `icu_rustc_binary()` has no `binary_name`).
var icuRustBinAttrMap = icuRustLibAttrMap

// ffxPluginAttrMap maps from attribute names in Bazel `ffx_plugin()` to GN parameter names.
// This map only includes attributes that have different names in Bazel and GN.
var ffxPluginAttrMap = mustMergeMaps(rustCommonAttrMap, map[string]string{
	"args_srcs":       "args_sources",
	"args_crate_root": "args_source_root",
})

// hostTestAttrMap maps from attribute names in Bazel host test rules to GN
// parameter names.
var hostTestAttrMap = map[string]string{
	"test_args": "args",
	"test_data": "data_deps",
}

// hostRustTestAttrMap maps from attribute names in `host_rustc_test()` to GN
// `rustc_test()` parameter names.
var hostRustTestAttrMap = mustMergeMaps(rustBinAttrMap, hostTestAttrMap)

// fidlAttrMap maps from attribute names in Bazel FIDL rules to GN parameter names.
// This map only includes attributes that have different names in Bazel and GN.
var fidlAttrMap = map[string]string{
	"category":     "sdk_category",
	"deps":         "public_deps",
	"library_name": "name",
}

// bindLibraryAttrMap maps from attribute names in Bazel `bind_library()` to GN
// `bind_library()` parameter names. This map only includes attributes that have
// different names in Bazel and GN.
var bindLibraryAttrMap = map[string]string{
	"api_area": "sdk_area",
	"category": "sdk_category",
	"deps":     "public_deps",
	"src":      "source",
}

// idkAttrMap maps from attribute name in Bazel IDK rules to GN parameter names.
// This map only includes attributes that have different names in Bazel and GN.
var idkAttrMap = mustMergeMaps(map[string]string{
	"api_area":      "sdk_area",
	"api_file_path": "api",
	"idk_name":      "sdk_name",

	// These are not identical because files in `hdrs_for_internal_use` need
	// to be added to GN's `public` as well. This takes care of populating
	// `sdk_headers_for_internal_use`, and `attrAssignmentToGN()` adds the files
	// to `public`.
	"hdrs_for_internal_use": "sdk_headers_for_internal_use",

	// Dependencies that are not reflected in the IDK, such as verification targets.
	// Supported by `idk_cc_source_library()`.
	"non_idk_implementation_deps": "non_sdk_deps",
}, platformDepsAttrMap)

// Lists of attribute names that are specific to Fuchsia and non-Fuchsia builds.
// These are used to add appropriate conditions in the GN file.
var idkFuchsiaSpecificAttrs = map[string]bool{
	"fuchsia_deps":                true,
	"fuchsia_implementation_deps": true,
}
var idkNonFuchsiaSpecificAttrs = map[string]bool{
	"non_fuchsia_deps": true,
}

// Maps from attribute name in Bazel IDK rules to GN `zx_library()` parameter
// names for attributes unique to `zx_library()` instances that are in the IDK.
// Use `idkZxAttrMap` instead.
// This map only includes attributes that have different names in Bazel and GN.
var zxInIDKAttrMap = map[string]string{
	"category": "sdk_publishable",
}

// genruleAttrMap maps from attribute name in Bazel genrule to GN parameter names.
var genruleAttrMap = map[string]string{
	"outs": "outputs",
}

// compiledActionAttrMap maps from attribute names in Bazel `compiled_action()`
// to GN `compiled_action()` parameter names.
//
// `tool` and `args` keep their names, but `args` is converted by
// `compiledActionArgsToGN()`, and `outs` are placed in `$target_gen_dir` by
// `compiledActionOutsTransformer()`.
var compiledActionAttrMap = map[string]string{
	"outs": "outputs",
}

// copyFileAttrMap maps from attribute names in Skylib `copy_file()` to GN
// `copy()` parameter names.
var copyFileAttrMap = map[string]string{
	"src": "sources",
	"out": "outputs",
}

// idkCcAttrMap maps from attribute name in Bazel IDK C++ rules to GN parameter names.
var idkCcAttrMap = mustMergeMaps(idkAttrMap, ccLibAttrMap)

// idkCcSharedAttrMap maps from attribute name in Bazel IDK C++ shared library
// rules to GN parameter names.
var idkCcSharedAttrMap = mustMergeMaps(idkCcAttrMap, map[string]string{
	"linkopts": "ldflags",
})

// idkZxAttrMap maps from attribute name in Bazel IDK C++ ZX rules to GN parameter names.
var idkZxAttrMap = mustMergeMaps(idkCcAttrMap, zxInIDKAttrMap)

// idkZxSharedAttrMap maps from attribute name in Bazel IDK C++ ZX shared
// library rules to GN parameter names.
var idkZxSharedAttrMap = mustMergeMaps(idkZxAttrMap, map[string]string{
	"linkopts": "ldflags",
})

// idkFIDLAttrMap maps from attribute name in Bazel IDK FIDL rules to GN parameter names.
var idkFIDLAttrMap = mustMergeMaps(idkAttrMap, fidlAttrMap)

// idkCcBinHostToolAttrMap maps from attribute names in Bazel IDK C++ host binary rules to GN parameter names.
var idkCcBinHostToolAttrMap = mustMergeMaps(idkAttrMap, ccBinAttrMap)

// idkRustBinAttrMap maps from attribute name in Bazel IDK Rust binary rules to GN parameter names.
var idkRustBinAttrMap = mustMergeMaps(idkAttrMap, rustBinAttrMap)

// structuredConfigRustLibAttrMap maps from attribute names in Bazel
// `fuchsia_structured_config_rust_lib()` to GN parameter names.
// This map only includes attributes that have different names in Bazel and GN.
var structuredConfigRustLibAttrMap = map[string]string{
	// `name` is the target name in Bazel, so the crate name uses a different
	// attribute.
	"crate_name": "name",
}

// fxComponentAttrMap maps from attribute names in Bazel `fx_component()` to GN
// `fuchsia_component()` parameter names.
var fxComponentAttrMap = map[string]string{
	"compiled_manifest": "cm_label",
}

// pythonBinAttrMap maps from attribute name in Bazel Python binary rules to GN parameter names.
var pythonBinAttrMap = map[string]string{
	"main": "main_source",
}

// pythonLibAttrMap maps from attribute names in Bazel Python library rules to GN parameter names.
var pythonLibAttrMap = map[string]string{
	"data": "data_deps",
}

// fuchsiaCcDsoAttrMap maps from attribute names in Bazel `fuchsia_cc_dso()` to
// GN `fuchsia_cc_dso()` parameter names. `async` is a reserved keyword in
// Starlark, so Bazel uses `is_async`.
var fuchsiaCcDsoAttrMap = mustMergeMaps(fxCcBinaryAttrMap, map[string]string{
	"is_async": "async",
})

// Driver rules use `src` and `dml` instead of GN's `rules` and `dml_label`.
var driverBindBytecodeAttrMap = map[string]string{
	"src": "rules",
	"dml": "dml_label",
}

var driverComponentAttrMap = map[string]string{
	"dml": "dml_label",
}

var dmlConstantsLibraryAttrMap = map[string]string{
	"src": "source",
}

var dmlParserAttrMap = map[string]string{
	"dml": "dml_label",
}

var dmlParsedAttrMap = map[string]string{
	"crate_root": "source_root",
	"dml":        "dml_label",
}

// A mapping from Bazel rule names to attribute mappings.
// Attribute mappings map from Bazel rule attributes that use different names in GN.
var attrMapsByRules = map[string]map[string]string{
	// Bazel
	"alias": aliasAttrMap,

	// Python
	"py_binary":  pythonBinAttrMap,
	"py_library": pythonLibAttrMap,

	// Link stubs of shared libraries that are not built from source.
	ccLinkStubFromIfsFileRule: ccLinkStubFromIfsFileAttrMap,

	// C++
	"cc_library":          ccLibAttrMap,
	"cc_binary":           ccBinAttrMap,
	"cc_binary_host_tool": ccBinAttrMap,
	"deprecated_do_not_use_legacy_dfv1_cc_driver": fxCcBinaryAttrMap,
	"fuchsia_cc_dso":       fuchsiaCcDsoAttrMap,
	"cc_driver":            fxCcBinaryAttrMap,
	"cc_fuzzer":            fxCcBinaryAttrMap,
	"fx_cc_binary":         fxCcBinaryAttrMap,
	"fx_cc_library":        fxCcLibAttrMap,
	"fx_cc_shared_library": fxCcSharedLibAttrMap,
	// Like `fx_cc_library()`, `deps` of `fx_cc_library_headers()` are public
	// (their headers propagate to dependents), which GN `library_headers()`
	// expects as `public_deps`. It uses `ccLibAttrMap` rather than
	// `fxCcLibAttrMap` because `fx_cc_library_headers()` does not accept
	// `build_flags` or `disable_build_flags`.
	"fx_cc_library_headers": ccLibAttrMap,
	"fx_cc_test_binary":     fxCcBinaryAttrMap,
	"icu_executable":        fxCcBinaryAttrMap,
	"icu_source_set":        fxCcLibAttrMap,
	"vulkan_executable":     fxCcBinaryAttrMap,
	"vulkan_test":           fxCcBinaryAttrMap,

	// Starnix Linux C++ executables.
	"starnix_linux_executable": starnixLinuxExecutableAttrMap,

	// C++ Zircon
	// `fx_cc_shared_library_zx()` wraps `fx_cc_shared_library()`, whereas the
	// source and static macros wrap `fx_cc_library()`. All support
	// `build_flags` and platform dep attributes.
	"fx_cc_shared_library_zx": fxCcSharedLibZxAttrMap,
	"fx_cc_source_library_zx": fxCcZxAttrMap,
	"fx_cc_static_library_zx": fxCcZxAttrMap,
	"hwreg_asm_header":        hwregAsmHeaderAttrMap,

	// Rust
	"fuchsia_rust_dso":       rustCommonAttrMap,
	"icu_rustc_binary":       icuRustBinAttrMap,
	"icu_rustc_library":      icuRustLibAttrMap,
	"icu_rustc_staticlib":    icuRustStaticlibAttrMap,
	"rust_binary":            rustBinAttrMap,
	"rust_driver":            rustCommonAttrMap,
	"rust_library":           rustCommonAttrMap,
	"rust_proc_macro":        rustCommonAttrMap,
	"rust_static_library":    rustCommonAttrMap,
	"rustc_binary":           rustBinAttrMap,
	"rustc_binary_host_tool": rustBinAttrMap,
	"rustc_cdylib":           rustCommonAttrMap,
	"rustc_dylib":            rustCommonAttrMap,
	"rustc_fuzzer":           rustCommonAttrMap,
	"rustc_library":          rustCommonAttrMap,
	"rustc_proc_macro":       rustCommonAttrMap,
	"rustc_staticlib":        rustCommonAttrMap,
	"rustc_test":             rustBinAttrMap,
	"host_rustc_test":        hostRustTestAttrMap,

	// Go
	"host_go_test": hostTestAttrMap,

	// FIDL
	"fidl_library":        idkFIDLAttrMap,
	"zither_fidl_library": fidlAttrMap,

	// IDK
	"idk_cc_shared_library":      idkCcSharedAttrMap,
	"idk_cc_shared_library_zx":   idkZxSharedAttrMap,
	"idk_cc_source_library":      idkCcAttrMap,
	"idk_cc_source_library_zx":   idkZxAttrMap,
	"idk_cc_static_library":      idkCcAttrMap,
	"idk_cc_static_library_zx":   idkZxAttrMap,
	"idk_cc_binary_host_tool":    idkCcBinHostToolAttrMap,
	"idk_go_binary_host_tool":    idkAttrMap,
	"idk_rustc_binary_host_tool": idkRustBinAttrMap,

	// Components
	"deprecated_do_not_use_legacy_dfv1_driver_component": driverComponentAttrMap,
	"driver_component":                          driverComponentAttrMap,
	"fuchsia_structured_config_rust_lib":        structuredConfigRustLibAttrMap,
	"fx_component":                              fxComponentAttrMap,
	"icu_fuchsia_component":                     fxComponentAttrMap,
	internalFxTestComponentRule:                 fxComponentAttrMap,
	internalFxTestComponentWithExpectationsRule: fxComponentAttrMap,

	// Tools
	"ffx_plugin": ffxPluginAttrMap,

	// Drivers
	"bind_library":            bindLibraryAttrMap,
	"dml_constants_library":   dmlConstantsLibraryAttrMap,
	"driver_bind_bytecode":    driverBindBytecodeAttrMap,
	"dml_parsed":              dmlParsedAttrMap,
	"dml_parser_cc_library":   mustMergeMaps(fxCcLibAttrMap, dmlParserAttrMap),
	"dml_parser_rust_library": mustMergeMaps(rustCommonAttrMap, dmlParserAttrMap),

	// Others
	"compiled_action": compiledActionAttrMap,
	copyFileRule:      copyFileAttrMap,
	// `gn_release_output` only exists on Bazel `devicetree()` to set GN
	// `release_output`; Bazel ignores it.
	"devicetree": {
		"gn_release_output": "release_output",
	},
	"devicetree_visitor": mustMergeMaps(fxCcLibAttrMap, map[string]string{
		"linkopts": "ldflags",
	}),
	"fuchsia_package_resource_collection": {
		"resources": "deps",
	},
	"genrule": genruleAttrMap,
	"metrics_registry": {
		"global_registry": "global",
	},
	"power_config": {
		"src": "value_file",
	},
	sanitizerExtraOptionsRule: {
		"variant_tags": "tags",
	},
}

var extraGnExpressionByRules = map[string][]string{
	"deprecated_do_not_use_legacy_dfv1_cc_driver": {`legacy = true`},
	"fx_cc_shared_library_zx":                     {`sdk = "shared"`},
	"fx_cc_source_library_zx":                     {`sdk = "source"`},
	"fx_cc_static_library_zx":                     {`sdk = "static"`},
	"idk_cc_shared_library_zx":                    {`sdk = "shared"`},
	"idk_cc_source_library_zx":                    {`sdk = "source"`},
	"idk_cc_static_library_zx":                    {`sdk = "static"`},
	// GN `cc_test_executable()` doesn't force `testonly`, and like GN `test()`,
	// keep test binaries out of tool_paths.json on host.
	"fx_cc_test_binary": {`testonly = true`, `emit_tool_path = false`},
}

// defaultGnExpressionByRules stores GN assignments that bazel2gn adds to targets
// of a Bazel rule unless a `# @bazel2gn:raw_attribute:` annotation on the target
// assigns the same variable, in which case the annotation replaces the default.
var defaultGnExpressionByRules = map[string][]string{
	// Bazel type checks Python targets with Pyrefly (`pyrefly_aspect`, opt out
	// with `tags = ["no-pyrefly"]`), so running mypy on the GN copies of
	// dual-built targets would only duplicate that check with a different type
	// checker. Override with `# @bazel2gn:raw_attribute:enable_mypy = true`.
	"py_binary":  {`enable_mypy = false`},
	"py_library": {`enable_mypy = false`},
}

// These identifiers with the same meanings are represented differently in Bazel
// and GN. specialIdentifiers maps from their Bazel representations to GN
// representations.
var specialIdentifiers = map[string]string{
	"True":  "true",
	"False": "false",
}

// specialTokens maps from special tokens in Bazel to their GN equivalents.
var specialTokens = map[syntax.Token]string{
	syntax.AND: "&&",
	syntax.OR:  "||",
}

// The following map from Bazel constraints to GN conditions.
//
// The first contains single constraints that appear in a list.
// The second contains variables representing an entire list.
//
// Only add new values when necessary as there are often more appropriate ways
// to express the same logic. For example, "HOST_CONSTRAINTS" is more
// appropriate than "@platforms//os:linux" in most cases. Also,
// "//build/bazel/platforms:fuchsia_platform_x64" may be more appropriate
// than using a list of "@platforms//os:fuchsia" and "@platforms//cpu:x86_64".
var bazelConstraintsToGNConditions = map[string]string{
	"@platforms//os:fuchsia":                       "is_fuchsia",
	"//build/bazel/platforms:linux_flavor_starnix": "is_linux && !is_host",
	"@platforms//cpu:arm":                          `current_cpu == "arm"`,
	"@platforms//cpu:armv7":                        `current_cpu == "arm"`,
	"@platforms//cpu:arm64":                        `current_cpu == "arm64"`,
	"@platforms//cpu:aarch64":                      `current_cpu == "arm64"`,
	"@platforms//cpu:riscv64":                      `current_cpu == "riscv64"`,
	"@platforms//cpu:x86_64":                       `current_cpu == "x64"`,
}
var bazelConstraintListVarsToGNConditions = map[string]string{
	"HOST_CONSTRAINTS":    "is_host",
	"HOST_OS_CONSTRAINTS": "is_host",
}

// bazelPackageListVarsToGNDeps maps Bazel list constants used in the
// `components` and `resources` of `fx_package()` to the GN dependencies that
// bring in the same targets.
//
// Bazel packages list every component and resource they contain, so these
// constants spell out the targets one by one. GN packages collect them
// through the metadata of their dependencies, so a group that depends on them
// is enough.
var bazelPackageListVarsToGNDeps = map[string][]string{
	// From //sdk/lib/driver_test_realm:driver_test_realm_deps.bzl. The GN
	// groups bundle the same components plus `driver_shared_libraries`, and
	// GN gets the Realm Builder server through the DriverTestRealm component.
	"DRIVER_TEST_REALM_COMPONENTS":                   {"//sdk/lib/driver_test_realm"},
	"DRIVER_TEST_REALM_COMPONENTS_NO_DRIVER_MANAGER": {"//sdk/lib/driver_test_realm:driver_test_realm_no_driver_manager"},
	// Elided by expandPackageListVars when either DriverTestRealm component
	// constant above is also present (those GN groups already include it).
	"DRIVER_TEST_REALM_RESOURCES": {"//src/devices/bin/driver_manager:driver_shared_libraries"},
	// From //src/storage/fshost/testing:defs.bzl. GN `test-fshost` depends on
	// the filesystem components that its configuration launches.
	"TEST_FSHOST_COMPONENTS": {"//src/storage/fshost/testing:test-fshost"},
}

// thirdPartyRustCrateVendoredRE matches Bazel third-party Rust crate dependency prefixes for purely
// vendored crates. It is used to extract the crate name from the dependency path.
var thirdPartyRustCrateVendoredRE = regexp.MustCompile(`^"\/\/third_party\/rust_crates\/vendor:`)

// thirdPartyRustCrateModifiedRE matches Bazel third-party Rust crate dependency prefixes for
// modified crates. It is used to extract the directory name from the dependency path.
var thirdPartyRustCrateModifiedRE = regexp.MustCompile(`^"\/\/third_party\/rust_crates\/.+\/([a-zA-Z0-9_\.-]+):?[^"]*`)

//go:embed third_party_target_map.json
var thirdPartyTargetMapJSON []byte

// thirdPartyBazelRepos maps from Bazel third-party repository and target labels to their GN equivalent
// dependency paths. The key is the Bazel label, and the value is the GN dependency path.
var thirdPartyBazelRepos = func() map[string]string {
	var m map[string]string
	if err := json.Unmarshal(thirdPartyTargetMapJSON, &m); err != nil {
		panic(fmt.Sprintf("Failed to unmarshal third_party_target_map.json: %v", err))
	}
	return m
}()

// coptToConfig maps from Bazel copt values to configs to use in GN.
var coptToConfig = map[string]string{
	"-Wno-implicit-fallthrough": "//build/config:Wno-implicit-fallthrough",
	"-Wno-vla-cxx-extension":    "//build/config:Wno-vla-cxx-extension",
	"-Wno-conversion":           "//build/config:Wno-conversion",

	// The following are GN `configs` rather than `copt` values. These must be
	// allowed because they both appear as `configs` by the time this map is used.
	// TODO(https://fxbug.dev/421888626): Properly specify the relevant flags in
	// Bazel and convert those to GN configs.
	":ring-config": ":ring-config",
	"//build/config/fuchsia:no_cpp_standard_library": "//build/config/fuchsia:no_cpp_standard_library",
	"//build/config:all_source":                      "//build/config:all_source",

	// The following are Bazel build_flags() targets, which have GN config()
	// equivalents with the same label.
	"//build/config/rust:bootfs": "//build/config/rust:bootfs",
}

// bazelAttrToGNAssignmentOps maps from Bazel attribute names to the assignment operators to use in GN.
//
// NOTE: Entries in this map should be clearly documented.
var bazelAttrToGNAssignmentOps = map[string]string{
	// `configs` in GN are rarely (never?) empty lists because we set them in BUILDCONFIG.gn.
	// Trying to overwrite a non-empty list in GN with a non-empty value will fail.
	// Simply replacing assignment with `+=` works for the initial use cases we need.
	// More complex mechanism may be required if we need to selectively overwrite config assignments.
	//
	// The same applies to all Bazel attributes that are converted to GN `configs`.
	"configs":     "+=", // Passed through some macros. Deprecated.
	"copts":       "+=", // Mapped to "configs" by `bazelCOptToGNConfig`. Deprecated.
	"build_flags": "+=", // Mapped to "configs" with the same labels.
	// `disable_build_flags` removes `build_flags()` from the defaults, which is
	// the equivalent of removing `config()`s from `configs` in GN.
	"disable_build_flags": "-=", // Mapped to "configs" with the same labels.
}

// attrAssignmentOpsByRules overrides `bazelAttrToGNAssignmentOps` for the
// attributes of specific Bazel rules.
var attrAssignmentOpsByRules = map[string]map[string]string{
	// `disable_build_flags` maps to the GN template's `remove_configs` list,
	// which is assigned rather than removed from.
	"starnix_linux_executable": {"disable_build_flags": "="},
}

// excludeToolchainTagsAttr is the name of the attribute that prevents building
// the target with specific toolchain tags (e.g. variants such as "asan", "heapdump").
const excludeToolchainTagsAttr = "exclude_toolchain_tags"

// excludeToolchainTagsAttrGNTemplates are the GN templates that accept
// `exclude_toolchain_tags` in GN.
var excludeToolchainTagsAttrGNTemplates = map[string]bool{
	"executable":          true,
	"loadable_module":     true,
	"shared_library":      true,
	"cc_test_executable":  true,
	"fuchsia_cc_dso":      true,
	"fuchsia_rust_driver": true,
	"fuchsia_rust_dso":    true,
	"icu_executable":      true,
	"icu_rustc_binary":    true,
	"rustc_binary":        true,
	"rustc_cdylib":        true,
	"rustc_dylib":         true,
	"rustc_library":       true,
	"rustc_test":          true,
}

// excludeToolchainTagsSupportedBazelRules are the Bazel rules that support
// `exclude_toolchain_tags` and `disable_instrumentation`.
var excludeToolchainTagsSupportedBazelRules = map[string]bool{
	"cc_binary_host_tool":    true,
	"fx_cc_binary":           true,
	"fx_cc_shared_library":   true,
	"fx_cc_test_binary":      true,
	"fuchsia_cc_dso":         true,
	"fuchsia_rust_dso":       true,
	"icu_executable":         true,
	"icu_rustc_binary":       true,
	"rust_driver":            true,
	"rustc_binary":           true,
	"rustc_binary_host_tool": true,
	"rustc_cdylib":           true,
	"rustc_dylib":            true,
	"rustc_library":          true,
	"rustc_test":             true,
	"host_rustc_test":        true,
}

// disableInstrumentationAttr is the name of the attribute on rules in
// `excludeToolchainTagsSupportedBazelRules` that prevents building the target
// with instrumented (e.g. sanitizer, coverage) variants.
const disableInstrumentationAttr = "disable_instrumentation"

// disableInstrumentationGN is the GN statement equivalent to
// `disable_instrumentation = True`.
const disableInstrumentationGN = `exclude_toolchain_tags = [ "instrumented" ]`

// execPropertiesAttr is the name of the common Bazel attribute setting
// execution properties (e.g. the RBE worker pool) of the actions of a target.
// It is never emitted verbatim in GN, see `execPropertiesToGN()`.
const execPropertiesAttr = "exec_properties"

// rbeUseLargeWorker is the name of the `exec_properties` value defined in
// //build/bazel/rbe:rbe.bzl that runs the actions of a target on large RBE
// workers.
const rbeUseLargeWorker = "RBE_USE_LARGE_WORKER"

// rustHighmemGN are the GN statements equivalent to
// `exec_properties = RBE_USE_LARGE_WORKER` on Rust targets: a large RBE worker
// when Rust RBE is enabled, or the local high memory pool otherwise. See
// //build/toolchain/concurrent_jobs.gni, which is imported by
// bazel_migration.gni.
//
// GN doesn't support nested scope access such as `a.b.c` in one expression,
// so the scope is assigned to a variable first.
var rustHighmemGN = []string{
	"_concurrent_jobs = concurrent_jobs.rust_highmem",
	"configs += _concurrent_jobs.configs",
	`forward_variables_from(_concurrent_jobs.vars, "*")`,
}

// rustHighmemGNTemplates are the GN templates that accept the `configs` and
// `pool` set by `rustHighmemGN`.
var rustHighmemGNTemplates = map[string]bool{
	"fuchsia_rust_driver": true,
	"fuchsia_rust_dso":    true,
	"icu_rustc_binary":    true,
	"icu_rustc_library":   true,
	"rustc_binary":        true,
	"rustc_cdylib":        true,
	"rustc_fuzzer":        true,
	"rustc_library":       true,
	"rustc_staticlib":     true,
	"rustc_test":          true,
}

// goThirdPartyAggregateDeps lists known third-party GN targets that include sources of multiple Go
// libraries in a single target. These deps need to be handled specially because in Bazel we have a
// 1:1 mapping between go_library targets and Go libraries.
var goThirdPartyAggregateDeps = []string{
	"//third_party/golibs:golang.org/x/crypto",
	"//third_party/golibs:gonum.org/v1/gonum",
	"//third_party/golibs:google.golang.org/protobuf",
}

// mustMergeMaps merges two input maps and return a new one with keys and values from
// both inputs.
//
// This function panics if m1 and m2 have duplicate keys. All these cases should be
// caught at build time so it's OK to panic here.
func mustMergeMaps(m1, m2 map[string]string) map[string]string {
	var m = maps.Clone(m1)
	for k, v := range m2 {
		if _, ok := m[k]; ok {
			panic(fmt.Sprintf("Duplicate key when merging maps: %q", k))
		}
		m[k] = v
	}
	return m
}
