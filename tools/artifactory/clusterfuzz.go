// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package artifactory

import (
	"errors"
	"fmt"
	"os"
	"path"
	"path/filepath"
	"time"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/fuzz"
)

type clusterFuzzModules interface {
	BuildDir() string
	Args() build.Args
	CheckoutArtifacts() []build.CheckoutArtifact
}

// ClusterFuzzUploads packages a standalone ClusterFuzz Fuchsia build archive
// and companion .srcmap.json when the build_clusterfuzz_bundle GN argument is
// enabled, returning top-level GCS uploads under destNamespace.
func ClusterFuzzUploads(mods *build.Modules, destNamespace string) ([]Upload, error) {
	return clusterFuzzUploads(mods, destNamespace, time.Now())
}

func clusterFuzzUploads(mods clusterFuzzModules, destNamespace string, now time.Time) ([]Upload, error) {
	var enabled bool
	if err := mods.Args().Get("build_clusterfuzz_bundle", &enabled); err != nil {
		if errors.Is(err, build.ErrArgNotSet) {
			return nil, nil
		}
		return nil, fmt.Errorf("failed to read build_clusterfuzz_bundle GN arg: %w", err)
	}
	if !enabled {
		return nil, nil
	}

	var jiriSnapshotPath string
	for _, artifact := range mods.CheckoutArtifacts() {
		if artifact.Name == "jiri_snapshot" {
			jiriSnapshotPath = artifact.Path
			if !filepath.IsAbs(jiriSnapshotPath) {
				jiriSnapshotPath = filepath.Join(mods.BuildDir(), jiriSnapshotPath)
			}
			break
		}
	}
	if jiriSnapshotPath == "" {
		return nil, fmt.Errorf("jiri_snapshot entry missing from checkout_artifacts.json")
	}

	outDir := filepath.Join(mods.BuildDir(), "clusterfuzz")
	if err := os.RemoveAll(outDir); err != nil {
		return nil, fmt.Errorf("failed to clean stale clusterfuzz directory %q: %w", outDir, err)
	}
	if err := os.MkdirAll(outDir, 0o755); err != nil {
		return nil, fmt.Errorf("failed to create clusterfuzz directory %q: %w", outDir, err)
	}

	revision := now.UTC().Format("20060102150405")
	zipName := fmt.Sprintf("fuchsia-%s.zip", revision)
	srcmapName := fmt.Sprintf("fuchsia-%s.srcmap.json", revision)

	zipPath := filepath.Join(outDir, zipName)
	if err := fuzz.WriteClusterFuzzBundleZip(mods.BuildDir(), zipPath); err != nil {
		return nil, fmt.Errorf("failed packaging ClusterFuzz bundle: %w", err)
	}

	srcmapPath := filepath.Join(outDir, srcmapName)
	if err := fuzz.WriteClusterFuzzSrcmap(jiriSnapshotPath, srcmapPath); err != nil {
		return nil, fmt.Errorf("failed generating ClusterFuzz srcmap: %w", err)
	}

	return []Upload{
		{
			Source:      zipPath,
			Destination: path.Join(destNamespace, zipName),
			Deduplicate: true,
		},
		{
			Source:      srcmapPath,
			Destination: path.Join(destNamespace, srcmapName),
			Deduplicate: true,
		},
	}, nil
}
