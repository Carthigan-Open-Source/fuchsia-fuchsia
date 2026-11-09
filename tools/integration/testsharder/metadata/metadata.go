// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package metadata

import (
	"fmt"
	"strings"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/lib/owners"
	"go.fuchsia.dev/fuchsia/tools/metadata"
)

type TestMetadata struct {
	// A list of owners for this directory.
	Owners []string `json:"owners,omitempty"`

	// The Google Issue Tracker component ID.
	ComponentID int `json:"component_id,omitempty"`
}

func GetMetadata(testSpecs []build.TestSpec, checkoutDir string) (map[string]TestMetadata, error) {
	resultMap := make(map[string]TestMetadata)
	for _, testSpec := range testSpecs {
		testName := testSpec.Test.Name
		sourceLabel := testSpec.Test.SourceLabel
		if sourceLabel == "" {
			return nil, fmt.Errorf("test %q has no source_label", testName)
		}
		if checkoutDir == "" {
			return nil, fmt.Errorf("checkout directory path cannot be empty")
		}
		// Strip off the toolchain, target name, and leading slashes.
		relativeTestDir := strings.Trim(strings.Split(strings.Split(sourceLabel, "(")[0], ":")[0], "/")
		dirOwners, err := owners.Find(checkoutDir, relativeTestDir)
		if err != nil {
			return nil, err
		}
		componentID, err := metadata.FindComponentID(checkoutDir, relativeTestDir)
		if err != nil {
			return nil, err
		}
		resultMap[testName] = TestMetadata{
			Owners:      dirOwners,
			ComponentID: int(componentID),
		}
	}
	return resultMap, nil
}
