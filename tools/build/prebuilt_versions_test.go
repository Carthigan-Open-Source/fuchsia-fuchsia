// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package build

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/google/go-cmp/cmp"
)

func TestGetPackageVersion(t *testing.T) {
	prebuiltVersions := []PrebuiltVersion{
		{
			Name:    "path/to/packageA",
			Version: "versionA",
		}, {
			Name:    "path/to/packageB/${platform}",
			Version: "versionB-x64",
		}, {
			Name:    "path/to/packageB/linux-arm64",
			Version: "versionB-arm64",
		},
	}
	testCases := []struct {
		name            string
		packageName     string
		expectedVersion string
		wantError       bool
	}{
		{
			name:            "packageA",
			packageName:     "path/to/packageA",
			expectedVersion: "versionA",
		}, {
			name:            "packageB for ${platform}",
			packageName:     "path/to/packageB/${platform}",
			expectedVersion: "versionB-x64",
		}, {
			name:            "packageB for arm64",
			packageName:     "path/to/packageB/linux-arm64",
			expectedVersion: "versionB-arm64",
		}, {
			name:        "missing package",
			packageName: "path/to/packageC",
			wantError:   true,
		},
	}
	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			version, err := GetPackageVersion(prebuiltVersions, tc.packageName)
			if version != tc.expectedVersion {
				t.Errorf("got %s, want %s", version, tc.expectedVersion)
			}
			if (err == nil) == tc.wantError {
				t.Errorf("got error [%v], want error? %t", err, tc.wantError)
			}
		})
	}
}

func TestLoadPrebuiltVersions(t *testing.T) {
	t.Run("Jiri XML manifest with localimport", func(t *testing.T) {
		dir := t.TempDir()
		mainManifest := filepath.Join(dir, "prebuilts")
		subManifest := filepath.Join(dir, "firmware")

		if err := os.WriteFile(mainManifest, []byte(`<?xml version="1.0" encoding="UTF-8"?>
<manifest>
  <imports>
    <localimport file="firmware"/>
    <localimport file="prebuilts"/>
  </imports>
  <packages>
    <package name="fuchsia/third_party/qemu/${platform}"
             version="git_revision:1111"
             platforms="linux-amd64,linux-arm64"/>
    <package name="fuchsia/third_party/android/aemu/release-gfxstream/${platform}"
             version="bid:16716839"
             platforms="linux-amd64,linux-arm64"/>
    <package name="fuchsia/third_party/android/aemu/release-gfxstream/${os=linux}-arm64"
             version="bid:14103599"
             platforms="linux-amd64"
             attributes="arm-sdk-tools"/>
  </packages>
</manifest>
`), 0o600); err != nil {
			t.Fatal(err)
		}

		if err := os.WriteFile(subManifest, []byte(`<?xml version="1.0" encoding="UTF-8"?>
<manifest>
  <imports>
    <localimport file="prebuilts"/>
  </imports>
  <packages>
    <package name="fuchsia/third_party/edk2"
             version="git_revision:2222,5"/>
  </packages>
</manifest>
`), 0o600); err != nil {
			t.Fatal(err)
		}

		got, err := LoadPrebuiltVersions(mainManifest)
		if err != nil {
			t.Fatalf("LoadPrebuiltVersions() unexpected error: %s", err)
		}
		want := []PrebuiltVersion{
			{Name: "fuchsia/third_party/qemu/${platform}", Version: "git_revision:1111"},
			{Name: "fuchsia/third_party/android/aemu/release-gfxstream/${platform}", Version: "bid:16716839"},
			{Name: "fuchsia/third_party/android/aemu/release-gfxstream/${os=linux}-arm64", Version: "bid:14103599"},
			{Name: "fuchsia/third_party/edk2", Version: "git_revision:2222,5"},
		}
		if diff := cmp.Diff(got, want); diff != "" {
			t.Errorf("LoadPrebuiltVersions() mismatch (-got +want):\n%s", diff)
		}

		v, err := GetPackageVersion(got, "fuchsia/third_party/android/aemu/release-gfxstream/${platform}")
		if err != nil || v != "bid:16716839" {
			t.Errorf("GetPackageVersion() = (%q, %v), want (%q, nil)", v, err, "bid:16716839")
		}
	})

	t.Run("relative parent localimport, diamond import, and root precedence", func(t *testing.T) {
		root := t.TempDir()
		mainDir := filepath.Join(root, "manifests")
		siblingDir := filepath.Join(root, "shared")
		if err := os.MkdirAll(mainDir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(siblingDir, 0o755); err != nil {
			t.Fatal(err)
		}

		if err := os.WriteFile(filepath.Join(mainDir, "prebuilts"), []byte(`<?xml version="1.0" encoding="UTF-8"?>
<manifest>
  <imports>
    <localimport file="../shared/a"/>
    <localimport file="../shared/b"/>
  </imports>
  <packages>
    <package name="fuchsia/third_party/3pp/bazel/${platform}" version="version:root">
      <instance name="fuchsia/third_party/3pp/bazel/linux-amd64" id="abc"/>
    </package>
  </packages>
</manifest>
`), 0o600); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(siblingDir, "a"), []byte(`<manifest>
  <imports>
    <localimport file="common"/>
    <localimport file="../manifests/prebuilts"/>
  </imports>
  <packages>
    <package name="fuchsia/third_party/3pp/bazel/${platform}" version="version:imported"/>
  </packages>
</manifest>
`), 0o600); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(siblingDir, "b"), []byte(`<manifest>
  <imports>
    <localimport file="common"/>
  </imports>
</manifest>
`), 0o600); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(siblingDir, "common"), []byte(`<manifest>
  <packages>
    <package name="fuchsia/third_party/edk2" version="git_revision:common"/>
  </packages>
</manifest>
`), 0o600); err != nil {
			t.Fatal(err)
		}

		// Test using a bare relative filename from mainDir to verify
		// canonicalized cycle detection against "../manifests/prebuilts".
		t.Chdir(mainDir)
		got, err := LoadPrebuiltVersions("prebuilts")
		if err != nil {
			t.Fatalf("LoadPrebuiltVersions() unexpected error: %s", err)
		}
		want := []PrebuiltVersion{
			{Name: "fuchsia/third_party/3pp/bazel/${platform}", Version: "version:root"},
			{Name: "fuchsia/third_party/3pp/bazel/${platform}", Version: "version:imported"},
			{Name: "fuchsia/third_party/edk2", Version: "git_revision:common"},
		}
		if diff := cmp.Diff(got, want); diff != "" {
			t.Errorf("LoadPrebuiltVersions() mismatch (-got +want):\n%s", diff)
		}
		v, err := GetPackageVersion(got, "fuchsia/third_party/3pp/bazel/${platform}")
		if err != nil || v != "version:root" {
			t.Errorf("GetPackageVersion() = (%q, %v), want (%q, nil)", v, err, "version:root")
		}
	})

	t.Run("error cases", func(t *testing.T) {
		dir := t.TempDir()
		cases := []struct {
			name    string
			content string
			missing bool
		}{
			{name: "missing file", missing: true},
			{name: "empty file", content: ""},
			{name: "malformed XML", content: "<manifest><packages>"},
			{name: "wrong XML root", content: "<notmanifest/>"},
			{name: "missing localimport", content: `<manifest><imports><localimport file="does_not_exist"/></imports></manifest>`},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				path := filepath.Join(dir, tc.name)
				if !tc.missing {
					if err := os.WriteFile(path, []byte(tc.content), 0o600); err != nil {
						t.Fatal(err)
					}
				}
				if _, err := LoadPrebuiltVersions(path); err == nil {
					t.Errorf("LoadPrebuiltVersions(%q) succeeded, want error", tc.name)
				}
			})
		}
	})
}
