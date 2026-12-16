// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package productbundle

import (
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
)

func TestRepositoryDeliveryBlobTypeJSONRoundTrip(t *testing.T) {
	tests := []struct {
		name         string
		input        string
		wantBlobType uint32
		wantHasField bool
	}{
		{
			name:         "omitted delivery_blob_type remains omitted on re-marshal",
			input:        `{"version":"2","product_name":"test","product_version":"16.0","partitions":{},"repositories":[{"name":"fuchsia.com","metadata_path":"repository","blobs_path":"blobs"}]}`,
			wantBlobType: 0,
			wantHasField: false,
		},
		{
			name:         "explicit delivery_blob_type is preserved on re-marshal",
			input:        `{"version":"2","product_name":"test","product_version":"17.0","partitions":{},"repositories":[{"name":"fuchsia.com","metadata_path":"repository","blobs_path":"blobs","delivery_blob_type":2}]}`,
			wantBlobType: 2,
			wantHasField: true,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			if err := os.WriteFile(filepath.Join(dir, "product_bundle.json"), []byte(tc.input), 0o600); err != nil {
				t.Fatalf("failed to write product_bundle.json: %v", err)
			}

			pb, err := Load(dir)
			if err != nil {
				t.Fatalf("Load() failed: %v", err)
			}
			if len(pb.Repositories) != 1 {
				t.Fatalf("got %d repositories, want 1", len(pb.Repositories))
			}
			if pb.Repositories[0].DeliveryBlobType != tc.wantBlobType {
				t.Errorf("got DeliveryBlobType %d, want %d", pb.Repositories[0].DeliveryBlobType, tc.wantBlobType)
			}

			marshaled, err := json.Marshal(pb)
			if err != nil {
				t.Fatalf("json.Marshal() failed: %v", err)
			}

			var raw struct {
				Repositories []map[string]any `json:"repositories"`
			}
			if err := json.Unmarshal(marshaled, &raw); err != nil {
				t.Fatalf("json.Unmarshal() of re-marshaled JSON failed: %v", err)
			}
			if len(raw.Repositories) != 1 {
				t.Fatalf("got %d re-marshaled repositories, want 1", len(raw.Repositories))
			}

			gotVal, hasField := raw.Repositories[0]["delivery_blob_type"]
			if hasField != tc.wantHasField {
				t.Fatalf("re-marshaled delivery_blob_type present = %v (value %v), want %v; json: %s", hasField, gotVal, tc.wantHasField, marshaled)
			}
			if tc.wantHasField && gotVal != float64(tc.wantBlobType) {
				t.Errorf("re-marshaled delivery_blob_type = %v, want %d", gotVal, tc.wantBlobType)
			}
		})
	}
}
