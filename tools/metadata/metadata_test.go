// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package metadata

import (
	"os"
	"path/filepath"
	"testing"
)

func TestFindComponentID(t *testing.T) {
	tests := []struct {
		name            string
		files           map[string]string
		relDir          string
		wantComponentID int64
	}{
		{
			name: "direct_metadata_file",
			files: map[string]string{
				"src/sys/METADATA.textproto": "trackers: { issue_tracker: { component_id: 1478143 } }",
			},
			relDir:          "src/sys",
			wantComponentID: 1478143,
		},
		{
			name: "inherits_from_ancestor_past_trackerless_metadata",
			files: map[string]string{
				"src/METADATA.textproto":     "trackers: { issue_tracker: { component_id: 42 } }",
				"src/sys/METADATA.textproto": "name: \"sys\"",
			},
			relDir:          "src/sys/child",
			wantComponentID: 42,
		},
		{
			name: "ignores_invalid_metadata_and_stops_before_root",
			files: map[string]string{
				"METADATA.textproto":         "trackers: { issue_tracker: { component_id: 99 } }",
				"src/sys/METADATA.textproto": "not valid textproto {{{",
			},
			relDir:          "src/sys",
			wantComponentID: 0,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			checkoutDir := t.TempDir()
			writeFiles(t, checkoutDir, tc.files)

			got, err := FindComponentID(checkoutDir, tc.relDir)
			if err != nil {
				t.Fatalf("FindComponentID(%q, %q) unexpected error: %v", checkoutDir, tc.relDir, err)
			}
			if got != tc.wantComponentID {
				t.Errorf("FindComponentID(%q) = %d, want %d", tc.relDir, got, tc.wantComponentID)
			}
		})
	}
}

func writeFiles(t *testing.T, root string, files map[string]string) {
	t.Helper()
	for rel, contents := range files {
		abs := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(abs), 0o755); err != nil {
			t.Fatalf("MkdirAll(%q) failed: %v", filepath.Dir(abs), err)
		}
		if err := os.WriteFile(abs, []byte(contents), 0o644); err != nil {
			t.Fatalf("WriteFile(%q) failed: %v", abs, err)
		}
	}
}
