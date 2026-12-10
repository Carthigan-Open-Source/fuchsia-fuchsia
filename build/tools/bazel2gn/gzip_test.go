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

func TestGzipToGN(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bazel  string
		wantGN string
	}{
		{
			name: "source file, used by a resource by target name",
			bazel: `gzip(
	name = "gzip_config",
	src = "data/config",
	output = "config.gz",
)

resource(
	name = "config",
	src = ":gzip_config",
	dest = "data/config.gz",
)`,
			wantGN: `gzip("gzip_config") {
	input = "data/config"
	output = "$target_gen_dir/config.gz"
}
resource("config") {
	sources = [
		"$target_gen_dir/config.gz",
	]
	outputs = [
		"data/config.gz",
	]
	deps = [
		":gzip_config",
	]
}`,
		},
		{
			name: "used by a resource by output file",
			bazel: `gzip(
	name = "gzip_config",
	src = "config.in",
	output = "out/config.gz",
)

resource(
	name = "config",
	src = "out/config.gz",
	dest = "data/config.gz",
)`,
			wantGN: `gzip("gzip_config") {
	input = "config.in"
	output = "$target_gen_dir/out/config.gz"
}
resource("config") {
	sources = [
		"$target_gen_dir/out/config.gz",
	]
	outputs = [
		"data/config.gz",
	]
	deps = [
		":gzip_config",
	]
}`,
		},
		{
			name: "all supported attributes",
			bazel: `gzip(
	name = "gzip_config",
	testonly = True,
	src = "config",
	output = "config.gz",
	tags = ["manual"],
	visibility = ["//src/foo:__pkg__"],
)`,
			wantGN: `gzip("gzip_config") {
	testonly = true
	input = "config"
	output = "$target_gen_dir/config.gz"
	visibility = [
		":*",
		"//src/foo:*",
	]
}`,
		},
		{
			name: "target_compatible_with",
			bazel: `gzip(
	name = "gzip_config",
	src = "config",
	output = "config.gz",
	target_compatible_with = ["@platforms//os:fuchsia"],
)`,
			wantGN: `if (is_fuchsia) {
	gzip("gzip_config") {
		input = "config"
		output = "$target_gen_dir/config.gz"
	}
}`,
		},
		{
			name: "skipped gzip",
			bazel: `# The GN copy is written by hand.
# @bazel2gn:skip
gzip(
	name = "gzip_config",
	src = ":generated_config",
	output = "config.gz",
)`,
			wantGN: ``,
		},
		{
			// A skipped gzip() of a generated file is not checked.
			name: "skipped gzip of a same-file output",
			bazel: `write_file(
	name = "config",
	out = "config.txt",
	content = ["a"],
)

# The GN copy is written by hand.
# @bazel2gn:skip
gzip(
	name = "gzip_config",
	src = "config.txt",
	output = "config.gz",
)`,
			wantGN: `generated_file("config") {
	outputs = [ "$target_gen_dir/config.txt" ]
	contents = "a"
}`,
		},
		{
			// The names and outputs of other targets don't affect a source file.
			name: "source file next to other targets",
			bazel: `write_file(
	name = "other",
	out = "other.txt",
	content = ["a"],
)

gzip(
	name = "gzip_config",
	src = "config",
	output = "config.gz",
)`,
			wantGN: `generated_file("other") {
	outputs = [ "$target_gen_dir/other.txt" ]
	contents = "a"
}
gzip("gzip_config") {
	input = "config"
	output = "$target_gen_dir/config.gz"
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

func TestGzipToGNErrors(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantErr string
	}{
		{
			name: "missing src",
			bazel: `gzip(
	name = "gzip_config",
	output = "config.gz",
)`,
			wantErr: "missing `src` attribute in gzip",
		},
		{
			name: "missing output",
			bazel: `gzip(
	name = "gzip_config",
	src = "config",
)`,
			wantErr: "missing `output` attribute in gzip",
		},
		{
			name: "src is a label in the package",
			bazel: `gzip(
	name = "gzip_config",
	src = ":generated_config",
	output = "config.gz",
)`,
			wantErr: "must be a source file in the package, not a label",
		},
		{
			name: "src is a label in another package",
			bazel: `gzip(
	name = "gzip_config",
	src = "//src/foo:config",
	output = "config.gz",
)`,
			wantErr: "must be a source file in the package, not a label",
		},
		{
			name: "src outside the package",
			bazel: `gzip(
	name = "gzip_config",
	src = "../config",
	output = "config.gz",
)`,
			wantErr: "must be a source file in the package",
		},
		{
			name: "src is not a string literal",
			bazel: `gzip(
	name = "gzip_config",
	src = CONFIG,
	output = "config.gz",
)`,
			wantErr: "gzip src:",
		},
		{
			name: "output outside the package",
			bazel: `gzip(
	name = "gzip_config",
	src = "config",
	output = "../config.gz",
)`,
			wantErr: "must be a path in the package",
		},
		{
			name: "unsupported attribute",
			bazel: `gzip(
	name = "gzip_config",
	src = "config",
	output = "config.gz",
	exec_properties = {},
)`,
			wantErr: `attribute "exec_properties" of gzip`,
		},
		{
			name: "raw_attribute annotation",
			bazel: `# @bazel2gn:raw_attribute:deps = [ ":foo" ]
gzip(
	name = "gzip_config",
	src = "config",
	output = "config.gz",
)`,
			wantErr: "raw_attribute annotation is not supported on gzip",
		},
		{
			name: "raw_attribute annotation on an attribute",
			bazel: `gzip(
	name = "gzip_config",
	# @bazel2gn:raw_attribute:deps = [ ":foo" ]
	src = "config",
	output = "config.gz",
)`,
			wantErr: "raw_attribute annotation is not supported on gzip",
		},
		{
			name: "skip annotation on src",
			bazel: `gzip(
	name = "gzip_config",
	# @bazel2gn:skip
	src = "config",
	output = "config.gz",
)`,
			wantErr: "skip annotation on attributes is not supported on gzip",
		},
		{
			name: "skip annotation on output",
			bazel: `gzip(
	name = "gzip_config",
	src = "config",
	# @bazel2gn:skip
	output = "config.gz",
)`,
			wantErr: "skip annotation on attributes is not supported on gzip",
		},
		{
			name: "src is the name of a same-file target",
			bazel: `write_file(
	name = "config",
	out = "config.txt",
	content = ["a"],
)

gzip(
	name = "gzip_config",
	src = "config",
	output = "config.gz",
)`,
			wantErr: `src "config" names the write_file() target "config" of the same file`,
		},
		{
			name: "src is the name of a skipped same-file target",
			bazel: `# @bazel2gn:skip
filegroup(
	name = "config",
	srcs = ["config.txt"],
)

gzip(
	name = "gzip_config",
	src = "config",
	output = "config.gz",
)`,
			wantErr: `src "config" names the filegroup() target "config" of the same file`,
		},
		{
			name: "src is the output of a same-file write_file",
			bazel: `write_file(
	name = "config",
	out = "config.txt",
	content = ["a"],
)

gzip(
	name = "gzip_config",
	src = "config.txt",
	output = "config.gz",
)`,
			wantErr: `src "config.txt" is an output of the target "config" of the same file`,
		},
		{
			name: "src is the output of a same-file copy_file",
			bazel: `copy_file(
	name = "copy_config",
	src = "config.in",
	out = "gen/config",
)

gzip(
	name = "gzip_config",
	src = "gen/config",
	output = "config.gz",
)`,
			wantErr: `src "gen/config" is an output of the target "copy_config" of the same file`,
		},
		{
			name: "src is an output of a same-file compiled_action",
			bazel: `compiled_action(
	name = "gen_config",
	outs = [
		"config.bin",
		"config.d",
	],
	args = ["$(location config.bin)"],
	tool = "//tools/gen",
)

gzip(
	name = "gzip_config",
	src = "./config.bin",
	output = "config.gz",
)`,
			wantErr: `src "./config.bin" is an output of the target "gen_config" of the same file`,
		},
		{
			name: "src is the output of another same-file gzip",
			bazel: `gzip(
	name = "gzip_config",
	src = "config",
	output = "config.gz",
)

gzip(
	name = "gzip_again",
	src = "config.gz",
	output = "config.gz.gz",
)`,
			wantErr: `src "config.gz" is an output of the target "gzip_config" of the same file`,
		},
		{
			name: "src is the output of a skipped same-file target",
			bazel: `# @bazel2gn:skip
genrule(
	name = "gen_config",
	outs = ["config.txt"],
	cmd = "echo a > $@",
)

gzip(
	name = "gzip_config",
	src = "config.txt",
	output = "config.gz",
)`,
			wantErr: `src "config.txt" is an output of the target "gen_config" of the same file`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := toSyntaxFile(t, tc.bazel)
			_, err := bazel2gn.FileToGN(f)
			if err == nil {
				t.Fatalf("FileToGN() succeeded, want error containing %q", tc.wantErr)
			}
			if !strings.Contains(err.Error(), tc.wantErr) {
				t.Errorf("FileToGN() error = %q, want it to contain %q", err, tc.wantErr)
			}
		})
	}
}
