// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package build

import (
	"encoding/xml"
	"fmt"
	"os"
	"path/filepath"
)

// PrebuiltVersionsLocation describes the location of the prebuilt versions
// manifest relative to the build dir.
type PrebuiltVersionsLocation struct {
	Location string `json:"location"`
}

// PrebuiltVersion represents an entry in the prebuilt versions manifest.
type PrebuiltVersion struct {
	// Name is the name of the prebuilt package.
	Name string `json:"name" xml:"name,attr"`

	// Version is the version of the package used in this build.
	Version string `json:"version" xml:"version,attr"`
}

type jiriManifest struct {
	XMLName      xml.Name          `xml:"manifest"`
	LocalImports []jiriLocalImport `xml:"imports>localimport"`
	Packages     []PrebuiltVersion `xml:"packages>package"`
}

type jiriLocalImport struct {
	File string `xml:"file,attr"`
}

func GetPackageVersion(prebuiltVersions []PrebuiltVersion, packageName string) (string, error) {
	for _, pkg := range prebuiltVersions {
		if pkg.Name == packageName {
			return pkg.Version, nil
		}
	}
	return "", fmt.Errorf("could not find package %s in prebuilt versions manifest", packageName)
}

func canonicalManifestPath(path string) string {
	if abs, err := filepath.Abs(path); err == nil {
		return abs
	}
	return filepath.Clean(path)
}

// LoadPrebuiltVersions loads prebuilt package versions from a Jiri XML
// manifest (such as //manifests/prebuilts) at the provided path, recursively
// following any `<localimport>` entries.
func LoadPrebuiltVersions(prebuiltVersionsPath string) ([]PrebuiltVersion, error) {
	return loadPrebuiltVersionsXML(prebuiltVersionsPath, make(map[string]bool))
}

func loadPrebuiltVersionsXML(manifestPath string, visited map[string]bool) ([]PrebuiltVersion, error) {
	key := canonicalManifestPath(manifestPath)
	if visited[key] {
		return nil, nil
	}
	visited[key] = true

	data, err := os.ReadFile(manifestPath)
	if err != nil {
		return nil, err
	}
	var manifest jiriManifest
	if err := xml.Unmarshal(data, &manifest); err != nil {
		return nil, fmt.Errorf("failed to parse Jiri XML manifest %q: %w", manifestPath, err)
	}

	versions := make([]PrebuiltVersion, 0, len(manifest.Packages))
	versions = append(versions, manifest.Packages...)

	manifestDir := filepath.Dir(manifestPath)
	for _, imp := range manifest.LocalImports {
		if imp.File == "" {
			continue
		}
		impPath := filepath.Join(manifestDir, imp.File)
		imported, err := loadPrebuiltVersionsXML(impPath, visited)
		if err != nil {
			return nil, err
		}
		versions = append(versions, imported...)
	}
	return versions, nil
}
