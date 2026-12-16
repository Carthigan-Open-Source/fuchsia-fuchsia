// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
)

func TestPowerConfigConversion(t *testing.T) {
	for _, tc := range []struct {
		name    string
		pkgPath string
		bazel   string
		wantGN  string
	}{
		{
			name:    "power_config with explicit output_name",
			pkgPath: "src/devices/block/drivers/sdmmc",
			bazel: `load("//tools/power_config/build:power_config.bzl", "power_config")

power_config(
    name = "sdio-power-config",
    src = "sdio_power_config.json5",
    output_name = "sdio_power_config.fidl",
)
`,
			wantGN: `power_config("sdio-power-config") {
	value_file = "sdio_power_config.json5"
	output_name = "sdio_power_config.fidl"
}`,
		},
		{
			name:    "power_config with colon-prefixed src testonly and visibility",
			pkgPath: "src/devices/bus/drivers/platform/test/power-integration-test",
			bazel: `power_config(
    name = "power-config",
    testonly = True,
    src = ":power_config.json5",
    visibility = ["//src/devices/bus:__subpackages__"],
)
`,
			wantGN: `power_config("power-config") {
	testonly = true
	value_file = "power_config.json5"
	visibility = [
		":*",
		"//src/devices/bus/*",
	]
}`,
		},
		{
			name:    "power_config src naming same-file compiled_action",
			pkgPath: "src/devices/foo",
			bazel: `compiled_action(
    name = "gen_json5",
    srcs = ["template.json5"],
    outs = ["generated.json5"],
    args = [
        "$(location :template.json5)",
        "$(location :generated.json5)",
    ],
    tool = "//src/devices/foo:gen_tool",
)

power_config(
    name = "power-config",
    src = ":gen_json5",
)
`,
			wantGN: `compiled_action("gen_json5") {
	sources = [
		"template.json5",
	]
	outputs = [
		"$target_gen_dir/generated.json5",
	]
	args = [
		rebase_path("template.json5", root_build_dir),
		rebase_path("$target_gen_dir/generated.json5", root_build_dir),
	]
	tool = "//src/devices/foo:gen_tool"
}
power_config("power-config") {
	value_file = "$target_gen_dir/generated.json5"
	deps = [
		":gen_json5",
	]
}`,
		},
		{
			name:    "power_config src naming same-file compiled_action output",
			pkgPath: "src/devices/foo",
			bazel: `compiled_action(
    name = "gen_json5",
    srcs = ["template.json5"],
    outs = ["generated.json5"],
    args = [
        "$(location :template.json5)",
        "$(location :generated.json5)",
    ],
    tool = "//src/devices/foo:gen_tool",
)

power_config(
    name = "power-config",
    src = ":generated.json5",
    output_name = "power_config.fidl",
)
`,
			wantGN: `compiled_action("gen_json5") {
	sources = [
		"template.json5",
	]
	outputs = [
		"$target_gen_dir/generated.json5",
	]
	args = [
		rebase_path("template.json5", root_build_dir),
		rebase_path("$target_gen_dir/generated.json5", root_build_dir),
	]
	tool = "//src/devices/foo:gen_tool"
}
power_config("power-config") {
	value_file = "$target_gen_dir/generated.json5"
	output_name = "power_config.fidl"
	deps = [
		":gen_json5",
	]
}`,
		},
		{
			name:    "power_config src naming same-file write_file",
			pkgPath: "src/devices/foo",
			bazel: `write_file(
    name = "json5",
    out = "power_config.json5",
    content = ["{}"],
)

power_config(
    name = "power-config",
    src = ":json5",
)
`,
			wantGN: `generated_file("json5") {
	outputs = [ "$target_gen_dir/power_config.json5" ]
	contents = "{}"
}
power_config("power-config") {
	value_file = "$target_gen_dir/power_config.json5"
	deps = [
		":json5",
	]
}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			gotLines, err := FileToGNForPackage(f, tc.pkgPath)
			if err != nil {
				t.Fatalf("FileToGNForPackage failed: %v", err)
			}
			gotGN := strings.Join(gotLines, "\n")
			if diff := cmp.Diff(tc.wantGN, gotGN); diff != "" {
				t.Errorf("GN output mismatch (-want +got):\n%s", diff)
			}
		})
	}
}

func TestPowerConfigConversionErrors(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			name: "src naming same-file genrule",
			bazel: `genrule(
    name = "gen_json5",
    srcs = ["template.json5"],
    outs = ["generated.json5"],
    cmd = "cp $< $@",
)

power_config(
    name = "power-config",
    src = ":gen_json5",
)
`,
			wantErr: `power_config("power-config"): ` + "`src`" + ` ":gen_json5" names same-file genrule() target "gen_json5"`,
		},
		{
			name: "src naming same-file compiled_action with multiple outputs",
			bazel: `compiled_action(
    name = "gen_json5",
    srcs = ["template.json5"],
    outs = [
        "a.json5",
        "b.json5",
    ],
    args = [
        "$(location :template.json5)",
        "$(location :a.json5)",
        "$(location :b.json5)",
    ],
    tool = "//src/devices/foo:gen_tool",
)

power_config(
    name = "power-config",
    src = "gen_json5",
)
`,
			wantErr: `power_config("power-config"): ` + "`src`" + ` "gen_json5" names same-file compiled_action() target "gen_json5"`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := ParseBytes("BUILD.bazel", []byte(tc.bazel))
			if err != nil {
				t.Fatalf("ParseBytes failed: %v", err)
			}
			_, err = FileToGNForPackage(f, "src/devices/foo")
			if err == nil {
				t.Fatalf("FileToGNForPackage succeeded, want error containing %q", tc.wantErr)
			}
			if !strings.Contains(err.Error(), tc.wantErr) {
				t.Errorf("FileToGNForPackage error = %q, want it to contain %q", err, tc.wantErr)
			}
		})
	}
}
