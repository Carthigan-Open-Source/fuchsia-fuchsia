// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package packages

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"testing"
)

// Verifies that genConfig parses root.json and produces the expected repository
// config JSON with root keys, version, threshold, and mirror URLs.
func TestGenConfig(t *testing.T) {
	dir := t.TempDir()
	rootJSON := `{
		"signatures": [],
		"signed": {
			"_type": "root",
			"consistent_snapshot": true,
			"expires": "2100-01-01T00:00:00Z",
			"keys": {
				"01acc7f6ba34c9303a8365c8c6093b3e4433e3a631f8ebaa1a4118467fc6d79a": {
					"keyid_hash_algorithms": ["sha256"],
					"keytype": "ed25519",
					"keyval": {
						"public": "1d4c564cb8466c49f97f042f5f3f242365ffd4210a9a1a82759d7d58afd66d71"
					},
					"scheme": "ed25519"
				}
			},
			"roles": {
				"root": {
					"keyids": ["01acc7f6ba34c9303a8365c8c6093b3e4433e3a631f8ebaa1a4118467fc6d79a"],
					"threshold": 2
				}
			},
			"spec_version": "1.0",
			"version": 3
		}
	}`
	if err := os.WriteFile(filepath.Join(dir, "root.json"), []byte(rootJSON), 0o644); err != nil {
		t.Fatal(err)
	}

	configURL, configHash, configBytes, err := genConfig(dir, "127.0.0.1", "fuchsia.com", 8083)
	if err != nil {
		t.Fatalf("genConfig failed: %v", err)
	}
	if configURL != "http://127.0.0.1:8083/fuchsia.com/config.json" {
		t.Errorf("got configURL %q, want %q", configURL, "http://127.0.0.1:8083/fuchsia.com/config.json")
	}
	if configHash == "" {
		t.Errorf("expected non-empty configHash")
	}

	var got map[string]any
	if err := json.Unmarshal(configBytes, &got); err != nil {
		t.Fatalf("failed to unmarshal config JSON: %v", err)
	}
	want := map[string]any{
		"repo_url": "fuchsia-pkg://fuchsia.com",
		"root_keys": []any{
			map[string]any{
				"type":  "ed25519",
				"value": "1d4c564cb8466c49f97f042f5f3f242365ffd4210a9a1a82759d7d58afd66d71",
			},
		},
		"mirrors": []any{
			map[string]any{
				"mirror_url":      "http://127.0.0.1:8083",
				"subscribe":       true,
				"blob_mirror_url": "http://127.0.0.1:8083/blobs",
			},
		},
		"root_version":   float64(3),
		"root_threshold": float64(2),
		"storage_type":   "ephemeral",
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("config mismatch:\ngot:  %#v\nwant: %#v", got, want)
	}
}
