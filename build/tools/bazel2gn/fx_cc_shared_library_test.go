// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn_test

import (
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
)

func TestFxCcSharedLibraryConversion(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "default output name",
			bazel: `fx_cc_shared_library(
	name = "foo",
	srcs = ["foo.cc"],
	visibility = ["//bar:__pkg__"],
	deps = [":foo_headers"],
)`,
			wantGN: `shared_library("foo") {
	sources = [
		"foo.cc",
	]
	visibility = [
		":*",
		"//bar:*",
	]
	public_deps = [
		":foo_headers",
	]
}`,
		},
		{
			name: "all supported attributes",
			bazel: `fx_cc_shared_library(
	name = "foo",
	srcs = ["foo.cc"],
	hdrs = ["foo.h"],
	build_flags = [":config"],
	disable_build_flags = ["//build/config:symbol_visibility_hidden"],
	disable_instrumentation = True,
	implementation_deps = [":bar"],
	public_configs = [":pub_config"],
	testonly = True,
	user_link_flags = ["-Wl,-z,defs"],
	deps = [
		":foo_headers",
		"//src/lib/fxl",  # @bazel2gn:path_overwrite://src/lib/fxl:fxl_gn
	],
)`,
			wantGN: `shared_library("foo") {
	sources = [
		"foo.cc",
	]
	public = [
		"foo.h",
	]
	configs += [
		":config",
	]
	configs -= [
		"//build/config:symbol_visibility_hidden",
	]
	exclude_toolchain_tags = [ "instrumented" ]
	deps = [
		":bar",
	]
	public_configs = [
		":pub_config",
	]
	testonly = true
	ldflags = [
		"-Wl,-z,defs",
	]
	public_deps = [
		":foo_headers",
		"//src/lib/fxl:fxl_gn",
	]
}`,
		},
		{
			name: "aspect_hints with implementation_deps",
			bazel: `fx_cc_shared_library(
	name = "foo",
	aspect_hints = [":hint"],
	implementation_deps = [":bar"],
)`,
			wantGN: `shared_library("foo") {
	deps = [
		":bar",
	]
	deps += [
		":hint",
	]
}`,
		},
		{
			name: "name with .so suffix",
			bazel: `fx_cc_shared_library(
	name = "libfoo.so",
	deps = [":foo_lib"],
)`,
			wantGN: `shared_library("libfoo.so") {
	output_name = "libfoo"
	public_deps = [
		":foo_lib",
	]
}`,
		},
		{
			name: "name with .so suffix and no lib prefix",
			bazel: `fx_cc_shared_library(
	name = "foo.so",
)`,
			wantGN: `shared_library("foo.so") {
	output_name = "foo"
	output_prefix_override = true
}`,
		},
		{
			name: "name with version suffix",
			bazel: `fx_cc_shared_library(
	name = "libfoo.so.1",
)`,
			wantGN: `shared_library("libfoo.so.1") {
	output_name = "libfoo"
	output_extension = "so.1"
}`,
		},
		{
			name: "shared_lib_name matching the GN default",
			bazel: `fx_cc_shared_library(
	name = "foo",
	shared_lib_name = "libfoo.so",
)`,
			wantGN: `shared_library("foo") {
}`,
		},
		{
			name: "shared_lib_name with lib prefix",
			bazel: `fx_cc_shared_library(
	name = "foo",
	shared_lib_name = "libbar.so",
)`,
			wantGN: `shared_library("foo") {
	output_name = "libbar"
}`,
		},
		{
			name: "shared_lib_name without lib prefix",
			bazel: `fx_cc_shared_library(
	name = "foo",
	shared_lib_name = "bar.so",
)`,
			wantGN: `shared_library("foo") {
	output_name = "bar"
	output_prefix_override = true
}`,
		},
		{
			name: "shared_lib_name equal to name without lib prefix",
			bazel: `fx_cc_shared_library(
	name = "foo",
	shared_lib_name = "foo.so",
)`,
			wantGN: `shared_library("foo") {
	output_prefix_override = true
}`,
		},
		{
			name: "shared_lib_name with version suffix",
			bazel: `fx_cc_shared_library(
	name = "foo",
	shared_lib_name = "libfoo.so.2",
)`,
			wantGN: `shared_library("foo") {
	output_extension = "so.2"
}`,
		},
		{
			name: "lib-prefixed name with shared_lib_name matching GN default",
			bazel: `fx_cc_shared_library(
	name = "libfoo",
	shared_lib_name = "libfoo.so",
)`,
			wantGN: `shared_library("libfoo") {
}`,
		},
		{
			name: "raw output_name annotation",
			bazel: `# @bazel2gn:raw_attribute:output_name = "bar"
fx_cc_shared_library(
	name = "libfoo.so",
)`,
			wantGN: `shared_library("libfoo.so") {
	output_name = "bar"
}`,
		},
		{
			name: "version_script alone",
			bazel: `fx_cc_shared_library(
	name = "zxio_standalone",
	build_flags = ["//build/config/fuchsia:static_cpp_standard_library"],
	version_script = "zxio_standalone.ld",
	visibility = [":__pkg__"],
	deps = [":zxio"],
)`,
			wantGN: `shared_library("zxio_standalone") {
	configs += [
		"//build/config/fuchsia:static_cpp_standard_library",
	]
	visibility = [
		":*",
	]
	public_deps = [
		":zxio",
	]
	inputs = [ "zxio_standalone.ld" ]
	ldflags = [ "-Wl,--version-script=" + rebase_path("zxio_standalone.ld", root_build_dir) ]
}`,
		},
		{
			name: "version_script with colon label",
			bazel: `fx_cc_shared_library(
	name = "foo",
	version_script = ":foo.ld",
)`,
			wantGN: `shared_library("foo") {
	inputs = [ "foo.ld" ]
	ldflags = [ "-Wl,--version-script=" + rebase_path("foo.ld", root_build_dir) ]
}`,
		},
		{
			name: "version_script with cross-package label",
			bazel: `fx_cc_shared_library(
	name = "foo",
	version_script = "//pkg/sub:foo.ld",
)`,
			wantGN: `shared_library("foo") {
	inputs = [ "//pkg/sub/foo.ld" ]
	ldflags = [ "-Wl,--version-script=" + rebase_path("//pkg/sub/foo.ld", root_build_dir) ]
}`,
		},
		{
			name: "version_script with user_link_flags",
			bazel: `fx_cc_shared_library(
	name = "foo",
	user_link_flags = ["-Wl,-z,defs"],
	version_script = "foo.ld",
)`,
			wantGN: `shared_library("foo") {
	ldflags = [
		"-Wl,-z,defs",
	]
	inputs = [ "foo.ld" ]
	ldflags += [ "-Wl,--version-script=" + rebase_path("foo.ld", root_build_dir) ]
}`,
		},
		{
			name: "version_script with conditional user_link_flags without default",
			bazel: `fx_cc_shared_library(
	name = "foo",
	user_link_flags = select({
		"@platforms//os:fuchsia": ["-Wl,-z,defs"],
	}),
	version_script = "foo.ld",
)`,
			wantGN: `shared_library("foo") {
	ldflags = []
	if (is_fuchsia) {
		ldflags = [
			"-Wl,-z,defs",
		]
	}
	inputs = [ "foo.ld" ]
	ldflags += [ "-Wl,--version-script=" + rebase_path("foo.ld", root_build_dir) ]
}`,
		},
		{
			name: "version_script with raw_attribute appends",
			bazel: `# @bazel2gn:raw_attribute:inputs += [ "extra.ld" ]
# @bazel2gn:raw_attribute:ldflags += [ "-Wl,-z,defs" ]
fx_cc_shared_library(
	name = "foo",
	version_script = "foo.ld",
)`,
			wantGN: `shared_library("foo") {
	inputs = [ "foo.ld" ]
	ldflags = [ "-Wl,--version-script=" + rebase_path("foo.ld", root_build_dir) ]
	inputs += [ "extra.ld" ]
	ldflags += [ "-Wl,-z,defs" ]
}`,
		},
		{
			name: "version_script set to None",
			bazel: `fx_cc_shared_library(
	name = "foo",
	version_script = None,
)`,
			wantGN: `shared_library("foo") {
}`,
		},
		{
			name: "fx_cc_shared_library_zx with version_script",
			bazel: `fx_cc_shared_library_zx(
	name = "foo",
	includes = ["include"],
	version_script = "foo.ld",
)`,
			wantGN: `zx_library("foo") {
	includes = [
		"include",
	]
	inputs = [ "foo.ld" ]
	ldflags = [ "-Wl,--version-script=" + rebase_path("foo.ld", root_build_dir) ]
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

func TestFxCcSharedLibraryConversionErrors(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			name: "additional_linker_inputs",
			bazel: `fx_cc_shared_library(
	name = "foo",
	additional_linker_inputs = ["foo.ld"],
)`,
			wantErr: `doesn't support attribute "additional_linker_inputs"`,
		},
		{
			name: "transitive_features",
			bazel: `fx_cc_shared_library(
	name = "foo",
	transitive_features = ["-asan"],
)`,
			wantErr: `doesn't support attribute "transitive_features"`,
		},
		{
			name: "allow_use_in_gn",
			bazel: `fx_cc_shared_library(
	name = "foo",
	allow_use_in_gn = True,
)`,
			wantErr: `doesn't support attribute "allow_use_in_gn"`,
		},
		{
			name: "non-literal shared_lib_name",
			bazel: `fx_cc_shared_library(
	name = "foo",
	shared_lib_name = select({
		"@platforms//os:fuchsia": "libfoo.so",
		"//conditions:default": "libbar.so",
	}),
)`,
			wantErr: "shared_lib_name of fx_cc_shared_library must be a string literal",
		},
		{
			name: "shared_lib_name in a subdirectory",
			bazel: `fx_cc_shared_library(
	name = "foo",
	shared_lib_name = "sub/libfoo.so",
)`,
			wantErr: "must not contain a subdirectory",
		},
		{
			name: "shared_lib_name without .so",
			bazel: `fx_cc_shared_library(
	name = "foo",
	shared_lib_name = "libfoo.dylib",
)`,
			wantErr: "must end with `.so` or contain `.so.`",
		},
		{
			name: "name in a subdirectory",
			bazel: `fx_cc_shared_library(
	name = "sub/foo",
)`,
			wantErr: "must not contain a subdirectory",
		},
		{
			name: "shared_lib_name and raw output_name annotation",
			bazel: `# @bazel2gn:raw_attribute:output_name = "bar"
fx_cc_shared_library(
	name = "foo",
	shared_lib_name = "libfoo.so",
)`,
			wantErr: "sets both shared_lib_name and a `# @bazel2gn:raw_attribute:output_name` annotation",
		},
		{
			name: "lib-prefixed name without .so or shared_lib_name",
			bazel: `fx_cc_shared_library(
	name = "libfoo",
)`,
			wantErr: `target "libfoo" without shared_lib_name would produce "liblibfoo.so"`,
		},
		{
			name: "liblib-prefixed shared_lib_name",
			bazel: `fx_cc_shared_library(
	name = "foo",
	shared_lib_name = "liblibfoo.so",
)`,
			wantErr: `output file name "liblibfoo.so" starting with "liblib" is not supported by GN shared_library()`,
		},
		{
			name: "non-literal version_script",
			bazel: `fx_cc_shared_library(
	name = "foo",
	version_script = select({
		"@platforms//os:fuchsia": "foo.ld",
		"//conditions:default": "bar.ld",
	}),
)`,
			wantErr: "version_script of fx_cc_shared_library must be a string literal",
		},
		{
			name: "empty version_script",
			bazel: `fx_cc_shared_library(
	name = "foo",
	version_script = "",
)`,
			wantErr: "version_script of fx_cc_shared_library must not be empty",
		},
		{
			name: "external repo version_script",
			bazel: `fx_cc_shared_library(
	name = "foo",
	version_script = "@other//:foo.ld",
)`,
			wantErr: "labels in external repositories are not supported",
		},
		{
			name: "version_script without file part",
			bazel: `fx_cc_shared_library(
	name = "foo",
	version_script = "//pkg/foo",
)`,
			wantErr: "expected a label of a file in the form //path/to:file",
		},
		{
			name: "version_script and raw inputs annotation",
			bazel: `# @bazel2gn:raw_attribute:inputs = [ "other.ld" ]
fx_cc_shared_library(
	name = "foo",
	version_script = "foo.ld",
)`,
			wantErr: "sets both version_script and a `# @bazel2gn:raw_attribute:inputs` annotation",
		},
		{
			name: "version_script and raw ldflags annotation",
			bazel: `# @bazel2gn:raw_attribute:ldflags = [ "-Wl,-z,defs" ]
fx_cc_shared_library(
	name = "foo",
	version_script = "foo.ld",
)`,
			wantErr: "sets both version_script and a `# @bazel2gn:raw_attribute:ldflags` annotation",
		},
		{
			name: "version_script with raw_overwrite",
			bazel: `fx_cc_shared_library(
	name = "foo",
	version_script = "foo.ld",  # @bazel2gn:raw_overwrite:"bar.ld"
)`,
			wantErr: "is not supported on version_script of fx_cc_shared_library",
		},
		{
			name: "version_script with path_overwrite",
			bazel: `fx_cc_shared_library(
	name = "foo",
	version_script = "foo.ld",  # @bazel2gn:path_overwrite:bar.ld
)`,
			wantErr: "is not supported on version_script of fx_cc_shared_library",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			_, err := bazelToGN(f)
			if err == nil {
				t.Fatalf("Unexpected success converting Bazel targets. Bazel source:\n%s", tc.bazel)
			}
			if !strings.Contains(err.Error(), tc.wantErr) {
				t.Errorf("Error %q does not contain %q", err, tc.wantErr)
			}
		})
	}
}
