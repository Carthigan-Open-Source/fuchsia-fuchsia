// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package bazel2gn

import (
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
)

func TestBoardDmlConversion(t *testing.T) {
	for _, tc := range []struct {
		name    string
		pkgPath string
		bazel   string
		wantGN  string
	}{
		{
			name:    "full board driver with custom dml_parsed dumper and resource",
			pkgPath: "src/devices/board/drivers/vim3-dml",
			bazel: `load("//build/bazel/rules/bind:driver_bind_bytecode.bzl", "driver_bind_bytecode")
load("//build/bazel/rules/drivers:board_dml_outputs.bzl", "board_dml_outputs")
load("//build/bazel/rules/drivers:dml_parsed.bzl", "dml_parsed")
load("//build/bazel/rules/drivers:driver_component.bzl", "driver_component")
load("//build/bazel/rules/packages:resources.bzl", "resource")

board_dml_outputs(
    name = "gen-board-config",
    srcs = [
        "meta/adc.shard.dml",
        ":meta/clock.shard.dml",
    ],
    board_name = "vim3-dml",
    dml = ":meta/vim3.dml",
    includes = ["//sdk/lib/syslog:client.shard"],
)

dml_parsed(
    name = "vim3-dml-parsed",
    srcs = [
        "src/driver_specific_data.rs",
        ":src/dump_parsed.rs",
    ],
    crate_root = ":src/dump_parsed.rs",
    dml = ":gen-board-config",
    golden = ":meta/vim3.dml.parsed",
    deps = [
        "//sdk/fidl/fuchsia.driver.metadata:fuchsia.driver.metadata_rust",
        "//third_party/rust_crates/vendor:phf",
    ],
)

driver_bind_bytecode(
    name = "vim3-dml-bind",
    bind_output = "vim3-dml.bindbc",
    dml = ":gen-board-config",
    deps = ["//src/devices/bind/fuchsia"],
)

resource(
    name = "board-config",
    src = ":gen-board-config",
    dest = "config/board-config.fidl",
)

driver_component(
    name = "component",
    cm_label = ":gen-board-config_manifest",
    deps = [
        ":board-config",
        ":vim3-dml-bind",
        ":vim3-dml-driver",
        ":vim3-dml-parsed",
    ],
)
`,
			wantGN: `fuchsia_board_dml("gen-board-config") {
	sources = [
		"meta/adc.shard.dml",
		"meta/clock.shard.dml",
	]
	board_name = "vim3-dml"
	dml = "meta/vim3.dml"
}
dml_parsed("vim3-dml-parsed") {
	sources = [
		"src/driver_specific_data.rs",
		"src/dump_parsed.rs",
	]
	source_root = "src/dump_parsed.rs"
	dml_label = ":gen-board-config"
	golden = "meta/vim3.dml.parsed"
	deps = [
		"//sdk/fidl/fuchsia.driver.metadata:fuchsia.driver.metadata_rust",
		"//third_party/rust_crates:phf",
	]
}
driver_bind_rules("vim3-dml-bind") {
	bind_output = "vim3-dml.bindbc"
	dml_label = ":gen-board-config"
	deps = [
		"//src/devices/bind/fuchsia",
	]
}
resource("board-config") {
	sources = [
		"$target_gen_dir/board-config.fidl",
	]
	outputs = [
		"config/board-config.fidl",
	]
	deps = [
		":gen-board-config",
	]
}
fuchsia_driver_component("component") {
	cm_label = ":gen-board-config_manifest"
	deps = [
		":board-config",
		":vim3-dml-bind",
		":vim3-dml-driver",
		":vim3-dml-parsed",
	]
}`,
		},
		{
			name:    "config-only board_dml_outputs and default dml_parsed",
			pkgPath: "src/devices/tests/generic-board",
			bazel: `board_dml_outputs(
    name = "gen-board-config",
    board_name = "fake-board-dml",
    dml = "tests/fake-board.dml",
)

resource(
    name = "board-config",
    src = ":gen-board-config",
    dest = "config/board-config.fidl",
)

dml_parsed(
    name = "fake-board-parsed",
    testonly = True,
    dml = ":gen-board-config",
    golden = "tests/fake-board.dml.parsed",
)
`,
			wantGN: `fuchsia_board_dml("gen-board-config") {
	board_name = "fake-board-dml"
	dml = "tests/fake-board.dml"
}
resource("board-config") {
	sources = [
		"$target_gen_dir/board-config.fidl",
	]
	outputs = [
		"config/board-config.fidl",
	]
	deps = [
		":gen-board-config",
	]
}
dml_parsed("fake-board-parsed") {
	testonly = true
	dml_label = ":gen-board-config"
	golden = "tests/fake-board.dml.parsed"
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
