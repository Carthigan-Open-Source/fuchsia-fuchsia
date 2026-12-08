// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package readme_fuchsia

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestValidate_ErrorLinks(t *testing.T) {
	tests := []struct {
		name         string
		readme       Readme
		expectedLink string
	}{
		{
			name: "missing name",
			readme: Readme{
				URL:              "https://example.com",
				Revision:         "1234",
				SecurityCritical: "no",
				Licenses:         []string{"MIT"},
				LicenseFiles:     []string{"LICENSE"},
			},
			expectedLink: "https://fuchsia.dev/fuchsia-src/development/source_code/third-party-metadata#name",
		},
		{
			name: "missing url and cpe",
			readme: Readme{
				Name:             "test",
				SecurityCritical: "no",
				Licenses:         []string{"MIT"},
				LicenseFiles:     []string{"LICENSE"},
			},
			expectedLink: "https://fuchsia.dev/fuchsia-src/development/source_code/third-party-metadata#url",
		},
		{
			name: "missing security critical",
			readme: Readme{
				Name:         "test",
				URL:          "https://example.com",
				Revision:     "1234",
				Licenses:     []string{"MIT"},
				LicenseFiles: []string{"LICENSE"},
			},
			expectedLink: "https://fuchsia.dev/fuchsia-src/development/source_code/third-party-metadata#security-critical",
		},
		{
			name: "invalid security critical",
			readme: Readme{
				Name:             "test",
				URL:              "https://example.com",
				Revision:         "1234",
				SecurityCritical: "maybe",
				Licenses:         []string{"MIT"},
				LicenseFiles:     []string{"LICENSE"},
			},
			expectedLink: "https://fuchsia.dev/fuchsia-src/development/source_code/third-party-metadata#security-critical",
		},
		{
			name: "missing license",
			readme: Readme{
				Name:             "test",
				URL:              "https://example.com",
				Revision:         "1234",
				SecurityCritical: "no",
				LicenseFiles:     []string{"LICENSE"},
			},
			expectedLink: "https://fuchsia.dev/fuchsia-src/development/source_code/third-party-metadata#license",
		},
		{
			name: "missing license file",
			readme: Readme{
				Name:             "test",
				URL:              "https://example.com",
				Revision:         "1234",
				SecurityCritical: "no",
				Licenses:         []string{"MIT"},
			},
			expectedLink: "https://fuchsia.dev/fuchsia-src/development/source_code/third-party-metadata#license-file",
		},
		{
			name: "unknown fields",
			readme: Readme{
				Name:             "test",
				URL:              "https://example.com",
				Revision:         "1234",
				SecurityCritical: "no",
				Licenses:         []string{"MIT"},
				LicenseFiles:     []string{"LICENSE"},
				UnknownFields:    []UnknownField{{Key: "Foo", Value: "Bar"}},
			},
			expectedLink: "https://fuchsia.dev/fuchsia-src/development/source_code/third-party-metadata#syntax",
		},
		{
			name: "invalid first party",
			readme: Readme{
				Name:             "test",
				URL:              "https://example.com",
				Revision:         "1234",
				SecurityCritical: "no",
				FirstParty:       "maybe",
				Licenses:         []string{"MIT"},
				LicenseFiles:     []string{"LICENSE"},
			},
			expectedLink: "https://fuchsia.dev/fuchsia-src/development/source_code/third-party-metadata",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			errs := Validate("", []*Readme{&tc.readme})
			if len(errs) == 0 {
				t.Fatalf("expected validation error, got none")
			}
			found := false
			for _, err := range errs {
				if strings.Contains(err.Error(), tc.expectedLink) {
					found = true
					break
				}
			}
			if !found {
				t.Errorf("expected error containing %q, got: %v", tc.expectedLink, errs)
			}
		})
	}
}

func TestValidate_FirstParty_Success(t *testing.T) {
	tmpDir := t.TempDir()
	if err := os.WriteFile(filepath.Join(tmpDir, "LICENSE"), []byte("MIT License"), 0644); err != nil {
		t.Fatalf("failed to write license file: %v", err)
	}

	readme := Readme{
		Name:             "test",
		URL:              "https://example.com",
		Revision:         "1234",
		SecurityCritical: "no",
		FirstParty:       "yes",
		Licenses:         []string{"MIT"},
		LicenseFiles:     []string{"LICENSE"},
	}
	errs := Validate(tmpDir, []*Readme{&readme})
	if len(errs) != 0 {
		t.Fatalf("expected validation success for valid FirstParty, got: %v", errs)
	}

	// Minimal first-party README with only Name and FirstParty
	minimalReadme := Readme{
		Name:       "test",
		FirstParty: "yes",
	}
	minimalErrs := Validate(tmpDir, []*Readme{&minimalReadme})
	if len(minimalErrs) != 0 {
		t.Fatalf("expected validation success for minimal FirstParty, got: %v", minimalErrs)
	}
}

func TestValidate_LineSpansAndReplacements(t *testing.T) {
	tmpDir := t.TempDir()
	readmeContent := `Name: sample_lib
URL: https://example.com
Revision: 1234
Security Critical: false
License: MIT
License File: NONEXISTENT_LICENSE
Unknown Directive: value
`
	readmePath := filepath.Join(tmpDir, "README.fuchsia")
	if err := os.WriteFile(readmePath, []byte(readmeContent), 0644); err != nil {
		t.Fatalf("failed to write test file: %v", err)
	}

	readmes, err := ParseFile(readmePath)
	if err != nil {
		t.Fatalf("failed to parse file: %v", err)
	}

	errs := Validate(tmpDir, readmes)
	if len(errs) != 3 {
		t.Fatalf("expected 3 validation errors, got %d: %v", len(errs), errs)
	}

	var foundSecurityCritical, foundLicenseFile, foundUnknownField bool
	for _, err := range errs {
		f, ok := err.(Finding)
		if !ok {
			t.Fatalf("expected error to be of type Finding, got %T", err)
		}
		if f.FilePath != readmePath {
			t.Errorf("expected FilePath %q, got %q", readmePath, f.FilePath)
		}

		if strings.Contains(f.Message, "Security Critical") {
			foundSecurityCritical = true
			if f.Line != 4 || f.EndLine != 4 {
				t.Errorf("expected Security Critical line span 4-4, got %d-%d", f.Line, f.EndLine)
			}
			if len(f.Replacements) == 0 || f.Replacements[0] != "Security Critical: no" {
				t.Errorf("expected replacement 'Security Critical: no', got %v", f.Replacements)
			}
		} else if strings.Contains(f.Message, "License File does not exist") {
			foundLicenseFile = true
			if f.Line != 6 || f.EndLine != 6 {
				t.Errorf("expected License File line span 6-6, got %d-%d", f.Line, f.EndLine)
			}
		} else if strings.Contains(f.Message, "Found unknown/invalid fields") {
			foundUnknownField = true
			if f.Line != 7 || f.EndLine != 7 {
				t.Errorf("expected Unknown Directive line span 7-7, got %d-%d", f.Line, f.EndLine)
			}
		}
	}

	if !foundSecurityCritical || !foundLicenseFile || !foundUnknownField {
		t.Errorf("missing expected errors: sec_crit=%v, lic_file=%v, unknown=%v", foundSecurityCritical, foundLicenseFile, foundUnknownField)
	}
}

func TestValidate_GeneratedNoticeFile(t *testing.T) {
	tmpDir := t.TempDir()
	if err := os.WriteFile(filepath.Join(tmpDir, "LICENSE"), []byte("MIT License"), 0644); err != nil {
		t.Fatalf("failed to write license file: %v", err)
	}
	if err := os.WriteFile(filepath.Join(tmpDir, "NOTICE.fuchsia"), []byte("Notice content"), 0644); err != nil {
		t.Fatalf("failed to write notice file: %v", err)
	}

	readme := Readme{
		Name:                 "test",
		URL:                  "https://example.com",
		Revision:             "1234",
		SecurityCritical:     "no",
		Licenses:             []string{"MIT"},
		LicenseFiles:         []string{"LICENSE"},
		GeneratedNoticeFiles: []string{"NOTICE.fuchsia"},
	}

	errs := Validate(tmpDir, []*Readme{&readme})
	if len(errs) != 0 {
		t.Fatalf("expected validation success for existing Generated Notice File, got: %v", errs)
	}

	readmeMissing := Readme{
		Name:                 "test",
		URL:                  "https://example.com",
		Revision:             "1234",
		SecurityCritical:     "no",
		Licenses:             []string{"MIT"},
		LicenseFiles:         []string{"LICENSE"},
		GeneratedNoticeFiles: []string{"NONEXISTENT_NOTICE"},
	}

	errsMissing := Validate(tmpDir, []*Readme{&readmeMissing})
	if len(errsMissing) == 0 {
		t.Fatalf("expected validation error for missing Generated Notice File, got none")
	}
	found := false
	for _, err := range errsMissing {
		if strings.Contains(err.Error(), "Generated Notice File does not exist") {
			found = true
			break
		}
	}
	if !found {
		t.Errorf("expected error containing 'Generated Notice File does not exist', got: %v", errsMissing)
	}
}

func TestValidate_GeneratedNoticeFile_CoLocatedWithReadme(t *testing.T) {
	tmpDir := t.TempDir()
	virtualDir := filepath.Join(tmpDir, "assets", "readmes", "prebuilt", "sample")
	if err := os.MkdirAll(virtualDir, 0755); err != nil {
		t.Fatalf("failed to create virtual dir: %v", err)
	}
	projectRoot := filepath.Join(tmpDir, "prebuilt", "sample")
	if err := os.MkdirAll(projectRoot, 0755); err != nil {
		t.Fatalf("failed to create project root: %v", err)
	}

	if err := os.WriteFile(filepath.Join(projectRoot, "LICENSE"), []byte("MIT License"), 0644); err != nil {
		t.Fatalf("failed to write license file: %v", err)
	}
	readme := Readme{
		FilePath:             filepath.Join(virtualDir, "README.fuchsia"),
		Name:                 "sample",
		URL:                  "https://example.com",
		Revision:             "1234",
		SecurityCritical:     "no",
		Licenses:             []string{"MIT"},
		LicenseFiles:         []string{"LICENSE"},
		GeneratedNoticeFiles: []string{"NOTICE.fuchsia"},
	}

	// Missing NOTICE.fuchsia in virtualDir should fail validation.
	errs := Validate(projectRoot, []*Readme{&readme})
	if len(errs) == 0 {
		t.Fatalf("expected validation failure when NOTICE.fuchsia is missing from virtualDir")
	}

	// Writing NOTICE.fuchsia into virtualDir should now succeed.
	if err := os.WriteFile(filepath.Join(virtualDir, "NOTICE.fuchsia"), []byte("Notice content"), 0644); err != nil {
		t.Fatalf("failed to write notice file: %v", err)
	}

	errs = Validate(projectRoot, []*Readme{&readme})
	if len(errs) != 0 {
		t.Fatalf("expected validation success for notice co-located with virtual README, got: %v", errs)
	}
}

func TestResolveProjectRoot_RootVirtualReadme(t *testing.T) {
	tmpDir := t.TempDir()
	if err := os.MkdirAll(filepath.Join(tmpDir, "tools", "check-licenses", "assets", "readmes"), 0755); err != nil {
		t.Fatalf("failed to create virtual root dir: %v", err)
	}
	if err := os.WriteFile(filepath.Join(tmpDir, "tools", "check-licenses", "config.json"), []byte("{}"), 0644); err != nil {
		t.Fatalf("failed to write config.json: %v", err)
	}
	if err := os.WriteFile(filepath.Join(tmpDir, "LICENSE"), []byte("BSD-2-Clause"), 0644); err != nil {
		t.Fatalf("failed to write root LICENSE: %v", err)
	}
	t.Setenv("FUCHSIA_DIR", "")

	readmePath := filepath.Join(tmpDir, "tools", "check-licenses", "assets", "readmes", "README.fuchsia")
	if got := ResolveProjectRoot("", readmePath); got != tmpDir {
		t.Fatalf("ResolveProjectRoot(%q) = %q, want %q", readmePath, got, tmpDir)
	}
	if got := formatProjectPath("", readmePath, tmpDir); got != "<project_path>" {
		t.Fatalf("formatProjectPath(%q) = %q, want %q", readmePath, got, "<project_path>")
	}

	readme := Readme{
		FilePath:         readmePath,
		Name:             "Fuchsia",
		URL:              "https://fuchsia.googlesource.com/fuchsia",
		Revision:         "HEAD",
		SecurityCritical: "yes",
		FirstParty:       "yes",
		Licenses:         []string{"BSD-2-Clause"},
		LicenseFiles:     []string{"LICENSE"},
	}
	if errs := ValidateWithOptions([]*Readme{&readme}, ValidateOptions{FuchsiaDir: tmpDir}); len(errs) != 0 {
		t.Fatalf("expected root virtual README with root-relative LICENSE to validate, got: %v", errs)
	}
}

func TestValidate_SourceFileIgnored(t *testing.T) {
	tmpDir := t.TempDir()
	readmeContent := `Name: sample_lib
URL: https://example.com
Revision: 1234
Security Critical: yes
License: MIT
License File: LICENSE
Source File: foo/bar.cc
Source File: baz/qux.cc
`
	if err := os.WriteFile(filepath.Join(tmpDir, "LICENSE"), []byte("MIT License"), 0644); err != nil {
		t.Fatalf("failed to write license file: %v", err)
	}
	readmePath := filepath.Join(tmpDir, "README.fuchsia")
	if err := os.WriteFile(readmePath, []byte(readmeContent), 0644); err != nil {
		t.Fatalf("failed to write test file: %v", err)
	}

	readmes, err := ParseFile(readmePath)
	if err != nil {
		t.Fatalf("failed to parse file: %v", err)
	}

	if len(readmes[0].UnknownFields) != 0 {
		t.Fatalf("expected 0 unknown fields, got: %v", readmes[0].UnknownFields)
	}

	errs := Validate(tmpDir, readmes)
	if len(errs) != 0 {
		t.Fatalf("expected 0 validation errors, got: %v", errs)
	}
}

func TestValidate_MissingLicenseRemediationMessage(t *testing.T) {
	tmpDir := t.TempDir()
	projDir := filepath.Join(tmpDir, "third_party", "no_license_proj")
	if err := os.MkdirAll(projDir, 0755); err != nil {
		t.Fatal(err)
	}
	readmePath := filepath.Join(projDir, "README.fuchsia")

	readme := Readme{
		FilePath:         readmePath,
		Name:             "no_license_proj",
		URL:              "https://example.com",
		Revision:         "1234",
		SecurityCritical: "no",
	}

	errs := Validate(projDir, []*Readme{&readme})
	if len(errs) != 2 {
		t.Fatalf("expected 2 validation errors (missing License and License File), got %d: %v", len(errs), errs)
	}
	for _, err := range errs {
		if !strings.Contains(err.Error(), "fx check-licenses policy add -bug BUG_ID AllProjectsMustHaveALicense") {
			t.Errorf("expected error to include policy add remediation command, got: %v", err)
		}
	}

	// Verify virtual README path formats to the logical project path in remediation message
	virtualReadmePath := filepath.Join(tmpDir, "vendor/google/tools/check-licenses/assets/readmes/prebuilt/vendor/foo/README.fuchsia")
	virtualReadme := readme
	virtualReadme.FilePath = virtualReadmePath
	virtualErrs := Validate("", []*Readme{&virtualReadme})
	for _, err := range virtualErrs {
		if !strings.Contains(err.Error(), "AllProjectsMustHaveALicense prebuilt/vendor/foo") {
			t.Errorf("expected virtual README error to format logical project path 'prebuilt/vendor/foo', got: %v", err)
		}
	}
}

func TestFindFuchsiaDir_WalksUpWithoutEnv(t *testing.T) {
	tmpRoot := t.TempDir()
	oldEnv := os.Getenv("FUCHSIA_DIR")
	defer os.Setenv("FUCHSIA_DIR", oldEnv)
	os.Setenv("FUCHSIA_DIR", "")

	// Create marker file tools/check-licenses/config.json
	cfgPath := filepath.Join(tmpRoot, "tools", "check-licenses", "config.json")
	if err := os.MkdirAll(filepath.Dir(cfgPath), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(cfgPath, []byte("{}"), 0644); err != nil {
		t.Fatal(err)
	}

	nested := filepath.Join(tmpRoot, "third_party", "foo", "bar")
	if got := FindFuchsiaDir(nested); got != tmpRoot {
		t.Errorf("expected FindFuchsiaDir(%q) = %q, got %q", nested, tmpRoot, got)
	}
}

func TestValidate_MultiBlockPolicyException(t *testing.T) {
	tmpRoot := t.TempDir()
	oldEnv := os.Getenv("FUCHSIA_DIR")
	defer os.Setenv("FUCHSIA_DIR", oldEnv)
	os.Setenv("FUCHSIA_DIR", tmpRoot)

	policyDir := filepath.Join(tmpRoot, "tools", "check-licenses", "assets", "configs", "policy_exceptions", "AllProjectsMustHaveALicense")
	if err := os.MkdirAll(policyDir, 0755); err != nil {
		t.Fatal(err)
	}
	policyJSON := `{
  "policy_exceptions": {
    "AllProjectsMustHaveALicense": [
      {
        "bug": "12345",
        "description": "exempt sub-project only",
        "paths": [
          "third_party/parent_proj/sub_exempt"
        ]
      }
    ]
  }
}`
	if err := os.WriteFile(filepath.Join(policyDir, "exempt.json"), []byte(policyJSON), 0644); err != nil {
		t.Fatal(err)
	}

	parentDir := filepath.Join(tmpRoot, "third_party", "parent_proj")
	subExemptDir := filepath.Join(parentDir, "sub_exempt")
	subNonExemptDir := filepath.Join(parentDir, "sub_non_exempt")
	for _, d := range []string{parentDir, subExemptDir, subNonExemptDir} {
		if err := os.MkdirAll(d, 0755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(parentDir, "LICENSE"), []byte("MIT"), 0644); err != nil {
		t.Fatal(err)
	}

	readmePath := filepath.Join(parentDir, "README.fuchsia")
	readmes := []*Readme{
		{
			FilePath:         readmePath,
			Name:             "parent_proj",
			URL:              "https://example.com",
			Revision:         "1234",
			SecurityCritical: "no",
			Licenses:         []string{"MIT"},
			LicenseFiles:     []string{"LICENSE"},
		},
		{
			FilePath:         readmePath,
			Name:             "sub_exempt",
			Location:         "sub_exempt",
			URL:              "https://example.com",
			Revision:         "1234",
			SecurityCritical: "no",
		},
		{
			FilePath:         readmePath,
			Name:             "sub_non_exempt",
			Location:         "sub_non_exempt",
			URL:              "https://example.com",
			Revision:         "1234",
			SecurityCritical: "no",
		},
	}

	errs := Validate(parentDir, readmes)
	// Only block [3] (sub_non_exempt) should emit missing License and License File errors.
	if len(errs) != 2 {
		t.Fatalf("expected 2 errors (for sub_non_exempt only), got %d: %v", len(errs), errs)
	}
	for _, err := range errs {
		if !strings.Contains(err.Error(), "[3]: Missing required field") {
			t.Errorf("expected error only on block [3], got: %v", err)
		}
	}
}

func TestValidateWithOptions_FindingCodes(t *testing.T) {
	tmpDir := t.TempDir()
	readme := &Readme{
		FilePath:             filepath.Join(tmpDir, "README.fuchsia"),
		FirstParty:           "maybe",
		SecurityCritical:     "maybe",
		LicenseFiles:         []string{"MISSING_LICENSE"},
		NonLicenseFiles:      []string{"MISSING_NON_LICENSE"},
		GeneratedNoticeFiles: []string{"MISSING_NOTICE"},
		UnknownFields:        []UnknownField{{Key: "Bogus", Value: "1"}},
	}
	subBlock := &Readme{
		FilePath:         filepath.Join(tmpDir, "README.fuchsia"),
		Name:             "sub",
		URL:              "https://example.com",
		Revision:         "1234",
		SecurityCritical: "no",
		Licenses:         []string{"MIT"},
		LicenseFiles:     []string{"MISSING_SUB_LICENSE"},
	}

	errs := ValidateWithOptions([]*Readme{readme, subBlock}, ValidateOptions{
		ProjectRoot:                tmpDir,
		HasMissingLicenseException: func(string) bool { return false },
	})

	gotCodes := make(map[FindingCode]bool)
	for _, err := range errs {
		f, ok := err.(Finding)
		if !ok {
			t.Fatalf("expected Finding error, got %T: %v", err, err)
		}
		if f.Code == "" {
			t.Errorf("expected non-empty Finding.Code for %q", f.Message)
		}
		gotCodes[f.Code] = true
	}

	wantCodes := []FindingCode{
		FindingCodeUnknownField,
		FindingCodeMissingName,
		FindingCodeInvalidFirstParty,
		FindingCodeMissingProvenance,
		FindingCodeInvalidSecurityCritical,
		FindingCodeMissingLicense,
		FindingCodeMissingLicenseFileOnDisk,
		FindingCodeMissingNonLicenseFile,
		FindingCodeMissingGeneratedNotice,
		FindingCodeMissingLocation,
	}
	for _, want := range wantCodes {
		if !gotCodes[want] {
			t.Errorf("missing expected Finding.Code %q (got %v)", want, gotCodes)
		}
	}
}

func TestValidateWithOptions_InjectableSeams(t *testing.T) {
	tmpRoot := t.TempDir()
	projDir := filepath.Join(tmpRoot, "third_party", "custom_exempt")
	if err := os.MkdirAll(projDir, 0755); err != nil {
		t.Fatal(err)
	}

	readme := &Readme{
		FilePath:         filepath.Join(projDir, "README.fuchsia"),
		Name:             "custom_exempt",
		URL:              "https://example.com",
		Revision:         "1234",
		SecurityCritical: "no",
	}

	var checkedPath string
	errs := ValidateWithOptions([]*Readme{readme}, ValidateOptions{
		ProjectRoot: projDir,
		FuchsiaDir:  tmpRoot,
		HasMissingLicenseException: func(relPath string) bool {
			checkedPath = relPath
			return relPath == "third_party/custom_exempt"
		},
	})
	if len(errs) != 0 {
		t.Fatalf("expected 0 errors with injected exception checker, got: %v", errs)
	}
	if checkedPath != "third_party/custom_exempt" {
		t.Errorf("HasMissingLicenseException called with %q, want %q", checkedPath, "third_party/custom_exempt")
	}

	errsAllow := ValidateWithOptions([]*Readme{readme}, ValidateOptions{
		ProjectRoot:         projDir,
		FuchsiaDir:          tmpRoot,
		AllowMissingLicense: true,
		HasMissingLicenseException: func(string) bool {
			t.Errorf("HasMissingLicenseException should not be called when AllowMissingLicense is true")
			return false
		},
	})
	if len(errsAllow) != 0 {
		t.Fatalf("expected 0 errors with AllowMissingLicense=true, got: %v", errsAllow)
	}

	errsMissing := ValidateWithOptions([]*Readme{readme}, ValidateOptions{
		ProjectRoot:                projDir,
		FuchsiaDir:                 tmpRoot,
		HasMissingLicenseException: func(string) bool { return false },
	})
	if len(errsMissing) != 2 {
		t.Fatalf("expected 2 errors (missing License and License File), got %d: %v", len(errsMissing), errsMissing)
	}
	codes := map[FindingCode]bool{}
	for _, err := range errsMissing {
		f, ok := err.(Finding)
		if !ok {
			t.Fatalf("expected Finding, got %T", err)
		}
		codes[f.Code] = true
	}
	if !codes[FindingCodeMissingLicense] || !codes[FindingCodeMissingLicenseFile] {
		t.Errorf("expected FindingCodeMissingLicense and FindingCodeMissingLicenseFile, got %v", codes)
	}

	// Placeholder project path ("<project_path>") must never be passed to injected callbacks.
	unanchored := &Readme{
		Name:             "unanchored",
		URL:              "https://example.com",
		Revision:         "1234",
		SecurityCritical: "no",
	}
	errsUnanchored := ValidateWithOptions([]*Readme{unanchored}, ValidateOptions{
		HasMissingLicenseException: func(relPath string) bool {
			t.Errorf("HasMissingLicenseException unexpectedly called with placeholder/empty path %q", relPath)
			return true
		},
	})
	if len(errsUnanchored) != 2 {
		t.Fatalf("expected 2 errors for unanchored readme without license, got %d: %v", len(errsUnanchored), errsUnanchored)
	}

	// Multi-block validation checks each block individually via HasMissingLicenseException.
	subDir := filepath.Join(projDir, "sub_non_exempt")
	if err := os.MkdirAll(subDir, 0755); err != nil {
		t.Fatal(err)
	}
	subBlock := &Readme{
		FilePath:         readme.FilePath,
		Name:             "sub_non_exempt",
		Location:         "sub_non_exempt",
		URL:              "https://example.com",
		Revision:         "1234",
		SecurityCritical: "no",
	}
	errsMulti := ValidateWithOptions([]*Readme{readme, subBlock}, ValidateOptions{
		ProjectRoot: projDir,
		FuchsiaDir:  tmpRoot,
		HasMissingLicenseException: func(relPath string) bool {
			return relPath == "third_party/custom_exempt"
		},
	})
	if len(errsMulti) != 2 {
		t.Fatalf("expected 2 errors for unexempted sub-block, got %d: %v", len(errsMulti), errsMulti)
	}
	for _, err := range errsMulti {
		if !strings.Contains(err.Error(), "[2]: Missing required field") {
			t.Errorf("expected error only on block [2], got: %v", err)
		}
	}

	// Relative FuchsiaDir is canonicalized before computing repo-relative paths.
	cwd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	if relRoot, err := filepath.Rel(cwd, tmpRoot); err == nil {
		var relChecked string
		errsRel := ValidateWithOptions([]*Readme{readme}, ValidateOptions{
			ProjectRoot: projDir,
			FuchsiaDir:  relRoot,
			HasMissingLicenseException: func(relPath string) bool {
				relChecked = relPath
				return relPath == "third_party/custom_exempt"
			},
		})
		if len(errsRel) != 0 {
			t.Fatalf("expected 0 errors with relative FuchsiaDir %q, got: %v", relRoot, errsRel)
		}
		if relChecked != "third_party/custom_exempt" {
			t.Errorf("HasMissingLicenseException with relative FuchsiaDir called with %q, want %q", relChecked, "third_party/custom_exempt")
		}
	}
}

func TestValidateWithOptions_RelativePathsFromSubdirectory(t *testing.T) {
	tmpRoot := t.TempDir()
	thirdPartyDir := filepath.Join(tmpRoot, "third_party")
	projDir := filepath.Join(thirdPartyDir, "sub_exempt")
	if err := os.MkdirAll(projDir, 0755); err != nil {
		t.Fatal(err)
	}

	origCwd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if chdirErr := os.Chdir(origCwd); chdirErr != nil {
			t.Errorf("failed to restore cwd %q: %v", origCwd, chdirErr)
		}
	}()

	// Case 1: Run from inside the project directory with relative "README.fuchsia".
	if err := os.Chdir(projDir); err != nil {
		t.Fatal(err)
	}
	readmeInProj := &Readme{
		FilePath:         "README.fuchsia",
		Name:             "sub_exempt",
		URL:              "https://example.com",
		Revision:         "1234",
		SecurityCritical: "no",
	}
	var checkedPath string
	errs := ValidateWithOptions([]*Readme{readmeInProj}, ValidateOptions{
		FuchsiaDir: tmpRoot,
		HasMissingLicenseException: func(relPath string) bool {
			checkedPath = relPath
			return relPath == "third_party/sub_exempt"
		},
	})
	if len(errs) != 0 {
		t.Fatalf("expected 0 errors from project dir, got: %v", errs)
	}
	if checkedPath != "third_party/sub_exempt" {
		t.Errorf("HasMissingLicenseException from project dir called with %q, want %q", checkedPath, "third_party/sub_exempt")
	}

	// Non-exempt remediation message should also report the repo-relative path instead of <project_path>.
	errsNonExempt := ValidateWithOptions([]*Readme{readmeInProj}, ValidateOptions{
		FuchsiaDir:                 tmpRoot,
		HasMissingLicenseException: func(string) bool { return false },
	})
	if len(errsNonExempt) != 2 {
		t.Fatalf("expected 2 errors for non-exempt relative README, got %d: %v", len(errsNonExempt), errsNonExempt)
	}
	for _, e := range errsNonExempt {
		if !strings.Contains(e.Error(), "AllProjectsMustHaveALicense third_party/sub_exempt") {
			t.Errorf("expected remediation with repo-relative path, got: %v", e)
		}
	}

	// Case 2: Run from parent third_party/ directory with relative "sub_exempt/README.fuchsia".
	if err := os.Chdir(thirdPartyDir); err != nil {
		t.Fatal(err)
	}
	readmeFromParent := &Readme{
		FilePath:         filepath.Join("sub_exempt", "README.fuchsia"),
		Name:             "sub_exempt",
		URL:              "https://example.com",
		Revision:         "1234",
		SecurityCritical: "no",
	}
	checkedPath = ""
	errs = ValidateWithOptions([]*Readme{readmeFromParent}, ValidateOptions{
		FuchsiaDir: tmpRoot,
		HasMissingLicenseException: func(relPath string) bool {
			checkedPath = relPath
			return relPath == "third_party/sub_exempt"
		},
	})
	if len(errs) != 0 {
		t.Fatalf("expected 0 errors from parent dir, got: %v", errs)
	}
	if checkedPath != "third_party/sub_exempt" {
		t.Errorf("HasMissingLicenseException from parent dir called with %q, want %q", checkedPath, "third_party/sub_exempt")
	}
}
