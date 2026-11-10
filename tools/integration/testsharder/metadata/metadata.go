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
	if len(testSpecs) == 0 {
		return resultMap, nil
	}
	ownersResolver, err := owners.NewResolver(checkoutDir)
	if err != nil {
		return nil, err
	}
	for _, testSpec := range testSpecs {
		testName := testSpec.Test.Name
		sourceLabel := testSpec.Test.SourceLabel
		if sourceLabel == "" {
			return nil, fmt.Errorf("test %q has no source_label", testName)
		}
		// Strip off the toolchain, target name, and leading slashes.
		relativeTestDir := strings.Trim(strings.Split(strings.Split(sourceLabel, "(")[0], ":")[0], "/")
		entries, err := ownersResolver.Find(relativeTestDir)
		if err != nil {
			return nil, err
		}
		var dirOwners []string
		if len(entries) > 0 {
			dirOwners = make([]string, len(entries))
			for i, entry := range entries {
				dirOwners[i] = entry.Email
			}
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
