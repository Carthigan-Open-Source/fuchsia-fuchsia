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

func TestGoldenGoProtoToGN(t *testing.T) {
	for _, tc := range []struct {
		name    string
		bazel   string
		wantGN  string
		wantErr string
	}{
		{
			name: "minimal",
			bazel: `
golden_go_proto(
    name = "metadata",
    srcs = ["metadata.proto"],
)
`,
			wantGN: `golden_go_proto("metadata") {
	sources = [
		"metadata.proto",
	]
}`,
		},
		{
			name: "descriptor set and protobuf full",
			bazel: `
golden_go_proto(
    name = "params",
    srcs = ["proto/params.proto"],
    generate_descriptor_set = True,
    import_protobuf_full = True,
)
`,
			wantGN: `golden_go_proto("params") {
	sources = [
		"proto/params.proto",
	]
	generate_descriptor_set = true
	import_protobuf_full = true
}`,
		},
		{
			name: "host constraint, multiple srcs, testonly, and visibility",
			bazel: `
golden_go_proto(
    name = "stardoc_output",
    srcs = [
        "proto/a.proto",
        "proto/b.proto",
    ],
    target_compatible_with = HOST_OS_CONSTRAINTS,
    testonly = True,
    visibility = ["//tools:__subpackages__"],
)
`,
			wantGN: `if (is_host) {
	golden_go_proto("stardoc_output") {
		sources = [
			"proto/a.proto",
			"proto/b.proto",
		]
		testonly = true
		visibility = [
			":*",
			"//tools/*",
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
