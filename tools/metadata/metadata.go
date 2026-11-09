// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Package metadata resolves METADATA.textproto files in a Fuchsia checkout.
package metadata

import (
	"errors"
	"io/fs"
	"os"
	"path/filepath"

	"google.golang.org/protobuf/encoding/prototext"

	metadatapb "go.fuchsia.dev/fuchsia/tools/metadata/proto"
)

// FindComponentID walks up from relDir toward checkoutDir, stopping before the
// checkout root, and returns the nearest non-zero Google Issue Tracker
// component ID from METADATA.textproto.
func FindComponentID(checkoutDir, relDir string) (int64, error) {
	currentDir := filepath.Join(checkoutDir, filepath.FromSlash(relDir))
	for loopDir := currentDir; loopDir != checkoutDir; loopDir = filepath.Dir(loopDir) {
		componentID, err := loadComponentID(filepath.Join(loopDir, "METADATA.textproto"))
		if err != nil {
			return 0, err
		}
		if componentID != 0 {
			return componentID, nil
		}
	}
	return 0, nil
}

func loadComponentID(path string) (int64, error) {
	b, err := os.ReadFile(path)
	if err != nil {
		// Ignore missing METADATA.textproto files.
		if errors.Is(err, fs.ErrNotExist) {
			return 0, nil
		}
		return 0, err
	}
	var metadata metadatapb.Metadata
	// Ignore invalid METADATA.textproto files.
	if err := prototext.Unmarshal(b, &metadata); err != nil {
		return 0, nil
	}
	// Only the first component ID is used if there are multiple; Google Issue
	// Tracker does not allow an issue to have multiple components.
	for _, tracker := range metadata.GetTrackers() {
		for _, issueTracker := range tracker.GetIssueTracker() {
			return issueTracker.GetComponentId(), nil
		}
	}
	return 0, nil
}
