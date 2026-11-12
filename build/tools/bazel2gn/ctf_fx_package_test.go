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

func TestCtfFxPackageFileToGN(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "package with a component",
			bazel: `fx_component_manifest(
	name = "manifest",
	testonly = True,
	component_name = "test_cases",
	manifest = "meta/test_cases.cml",
)

fx_component(
	name = "component",
	testonly = True,
	compiled_manifest = ":manifest",
)

ctf_fx_package(
	name = "pkg",
	package_name = "foo_test_cases",
	components = [":component"],
)`,
			wantGN: `fuchsia_component_manifest("manifest") {
	testonly = true
	component_name = "test_cases"
	manifest = "meta/test_cases.cml"
}
fuchsia_component("component") {
	testonly = true
	cm_label = ":manifest"
}
ctf_fuchsia_package("pkg") {
	testonly = true
	package_name = "foo_test_cases"
	deps = [
		":component",
	]
}`,
		},
		{
			// Unlike the GN copy of a test package, the GN copy of a CTF
			// package keeps the package name.
			name: "all supported attributes",
			bazel: `ctf_fx_package(
	name = "pkg",
	testonly = True,
	package_name = "foo-tests",
	components = [
		":component",
		"//src/foo:other_component",
	],
	subpackages = ["//src/bar:pkg"],
	tags = ["manual"],
	test_component_names = ["test_root"],
	visibility = ["//src/foo:__subpackages__"],
)`,
			wantGN: `ctf_fuchsia_package("pkg") {
	testonly = true
	package_name = "foo-tests"
	deps = [
		":component",
		"//src/foo:other_component",
	]
	subpackages = [
		"//src/bar:pkg",
	]
	test_component_names = [
		"test_root",
	]
	visibility = [
		":*",
		"//src/foo/*",
	]
}`,
		},
		{
			name: "package_name defaults to name",
			bazel: `ctf_fx_package(
	name = "foo-tests",
	components = [":component"],
)`,
			wantGN: `ctf_fuchsia_package("foo-tests") {
	testonly = true
	package_name = "foo-tests"
	deps = [
		":component",
	]
}`,
		},
		{
			name: "skipped package",
			bazel: `# The GN copy is written by hand.
# @bazel2gn:skip
ctf_fx_package(
	name = "pkg",
	package_name = "foo-tests",
	resources = [":data"],
)`,
			wantGN: ``,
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

func TestCtfFxPackageErrors(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			name: "unsupported attribute",
			bazel: `ctf_fx_package(
	name = "pkg",
	package_name = "foo-tests",
	resources = [":data"],
)`,
			wantErr: `attribute "resources" of ctf_fx_package`,
		},
		{
			name: "raw attribute annotation",
			bazel: `# @bazel2gn:raw_attribute: deps += [ ":extra" ]
ctf_fx_package(
	name = "pkg",
	package_name = "foo-tests",
)`,
			wantErr: "raw_attribute annotation is not supported on ctf_fx_package",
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
