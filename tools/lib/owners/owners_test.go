// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package owners

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/google/go-cmp/cmp"
)

func TestFind(t *testing.T) {
	tests := []struct {
		name       string
		files      map[string]string
		relDir     string
		wantOwners []string
	}{
		{
			name: "single_owners_file",
			files: map[string]string{
				"src/sys/OWNERS": "carverforbes@google.com",
			},
			relDir:     "src/sys",
			wantOwners: []string{"carverforbes@google.com"},
		},
		{
			name: "owners_file_with_include",
			files: map[string]string{
				"src/OWNERS":     "carverforbes@google.com",
				"src/sys/OWNERS": "include /src/OWNERS\ntestgoogler@google.com",
			},
			relDir:     "src/sys",
			wantOwners: []string{"testgoogler@google.com", "carverforbes@google.com"},
		},
		{
			name: "nested_includes_preserve_proximity_order_and_deduplicate",
			files: map[string]string{
				"src/OWNERS":     "include /src/sys/OWNERS\numbrella1@google.com\nleaf@google.com\numbrella2@google.com",
				"src/sub/OWNERS": "include /src/OWNERS\nsubsystem@google.com",
				"src/sys/OWNERS": "include /src/sub/OWNERS\nleaf@google.com\nleaf2@google.com",
			},
			relDir: "src/sys",
			wantOwners: []string{
				"leaf@google.com",
				"leaf2@google.com",
				"subsystem@google.com",
				"umbrella1@google.com",
				"umbrella2@google.com",
			},
		},
		{
			name: "stops_before_checkout_root_owners",
			files: map[string]string{
				"OWNERS": "global@google.com",
			},
			relDir: "src/sys",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			checkoutDir := t.TempDir()
			writeFiles(t, checkoutDir, tc.files)

			gotOwners, err := Find(checkoutDir, tc.relDir)
			if err != nil {
				t.Fatalf("Find(%q, %q) unexpected error: %v", checkoutDir, tc.relDir, err)
			}
			if diff := cmp.Diff(tc.wantOwners, gotOwners); diff != "" {
				t.Errorf("Find(%q) diff (-want +got):\n%s", tc.relDir, diff)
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
