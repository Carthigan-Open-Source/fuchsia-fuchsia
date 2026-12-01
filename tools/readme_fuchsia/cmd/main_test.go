// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"go.fuchsia.dev/fuchsia/tools/readme_fuchsia"
)

func execCLI(args []string, fuchsiaDir string) (int, string, string) {
	var stdout, stderr bytes.Buffer
	code := execute(args, options{
		programName: "readme_fuchsia",
		stdout:      &stdout,
		stderr:      &stderr,
		fuchsiaDir:  fuchsiaDir,
	})
	return code, stdout.String(), stderr.String()
}

func TestExecute_UsageAndHelp(t *testing.T) {
	code, stdout, stderr := execCLI(nil, "")
	if code != exitUsage {
		t.Errorf("no args exit code = %d, want %d", code, exitUsage)
	}
	if !strings.Contains(stderr, "Usage: readme_fuchsia") {
		t.Errorf("expected usage on stderr, got %q", stderr)
	}

	for _, helpArg := range []string{"help", "-h", "--help"} {
		code, stdout, stderr = execCLI([]string{helpArg}, "")
		if code != exitOK {
			t.Errorf("%q exit code = %d, want %d (stderr=%q)", helpArg, code, exitOK, stderr)
		}
		if !strings.Contains(stdout, "Commands: validate, format, get, set, add, help") {
			t.Errorf("%q stdout missing commands list: %q", helpArg, stdout)
		}
	}

	code, _, stderr = execCLI([]string{"unknown-cmd"}, "")
	if code != exitUsage {
		t.Errorf("unknown command exit code = %d, want %d", code, exitUsage)
	}
	if !strings.Contains(stderr, "Unknown command: unknown-cmd") {
		t.Errorf("expected unknown command message on stderr, got %q", stderr)
	}

	code, _, stderr = execCLI([]string{"validate", "--unknown-flag", "README.fuchsia"}, "")
	if code != exitUsage {
		t.Errorf("unknown flag exit code = %d, want %d", code, exitUsage)
	}
	if !strings.Contains(stderr, "flag provided but not defined") {
		t.Errorf("expected unknown flag diagnostic on stderr, got %q", stderr)
	}
}

func TestValidate_FailureMessage(t *testing.T) {
	tmpDir := t.TempDir()
	readmePath := filepath.Join(tmpDir, "README.fuchsia")

	content := `Name: test_lib
URL: https://example.com
Revision: 12345
License: MIT
License File: LICENSE
`
	if err := os.WriteFile(readmePath, []byte(content), 0644); err != nil {
		t.Fatalf("failed to write test file: %v", err)
	}
	if err := os.WriteFile(filepath.Join(tmpDir, "LICENSE"), []byte("MIT License"), 0644); err != nil {
		t.Fatalf("failed to write license file: %v", err)
	}

	code, _, stderr := execCLI([]string{"validate", readmePath}, "")
	if code != exitError {
		t.Fatalf("validate failure exit code = %d, want %d", code, exitError)
	}

	lines := strings.Split(strings.TrimSpace(stderr), "\n")
	if len(lines) < 2 {
		t.Fatalf("expected at least 2 lines of stderr output, got %d: %q", len(lines), stderr)
	}
	if !strings.HasPrefix(lines[0], "validation failed for") {
		t.Errorf("expected first line to start with 'validation failed for', got %q", lines[0])
	}
	if !strings.Contains(lines[1], "Missing required field 'Security Critical'") {
		t.Errorf("expected second line to contain missing Security Critical error, got %q", lines[1])
	}
	if !strings.Contains(lines[1], "https://fuchsia.dev/fuchsia-src/development/source_code/third-party-metadata#security-critical") {
		t.Errorf("expected second line to contain metadata doc anchor, got %q", lines[1])
	}
}

func TestValidate_SuccessAndAllowMissingLicense(t *testing.T) {
	tmpDir := t.TempDir()
	readmePath := filepath.Join(tmpDir, "README.fuchsia")

	content := `Name: test_lib
URL: https://example.com
Revision: 12345
Security Critical: no
License: MIT
License File: LICENSE
`
	if err := os.WriteFile(readmePath, []byte(content), 0644); err != nil {
		t.Fatalf("failed to write test file: %v", err)
	}
	if err := os.WriteFile(filepath.Join(tmpDir, "LICENSE"), []byte("MIT License"), 0644); err != nil {
		t.Fatalf("failed to write license file: %v", err)
	}

	code, stdout, stderr := execCLI([]string{"validate", readmePath}, "")
	if code != exitOK {
		t.Fatalf("validate exit code = %d, want %d (stderr=%q)", code, exitOK, stderr)
	}
	if !strings.Contains(stdout, "Validation passed for") {
		t.Errorf("expected validation passed on stdout, got %q", stdout)
	}

	noLicensePath := filepath.Join(tmpDir, "NO_LIC_README.fuchsia")
	noLicContent := `Name: test_lib
URL: https://example.com
Revision: 12345
Security Critical: no
`
	if err := os.WriteFile(noLicensePath, []byte(noLicContent), 0644); err != nil {
		t.Fatalf("failed to write test file: %v", err)
	}
	code, _, stderr = execCLI([]string{"validate", "--allow-missing-license", noLicensePath}, "")
	if code != exitOK {
		t.Fatalf("validate --allow-missing-license exit code = %d, want %d (stderr=%q)", code, exitOK, stderr)
	}
}

func TestFormat_StdoutAndInPlace(t *testing.T) {
	tmpDir := t.TempDir()
	readmePath := filepath.Join(tmpDir, "README.fuchsia")

	unformatted := `License File: NOTICE, LICENSE
Name: demo
URL: https://example.com
`
	if err := os.WriteFile(readmePath, []byte(unformatted), 0644); err != nil {
		t.Fatalf("failed to write test file: %v", err)
	}

	code, stdout, stderr := execCLI([]string{"format", "--stdout", readmePath}, "")
	if code != exitOK {
		t.Fatalf("format --stdout exit code = %d, want %d (stderr=%q)", code, exitOK, stderr)
	}
	want := "Name: demo\nURL: https://example.com\n\nLicense File: LICENSE\nLicense File: NOTICE\n"
	if stdout != want {
		t.Errorf("format --stdout =\n%q\nwant:\n%q", stdout, want)
	}

	// Ensure --stdout did not modify the file on disk.
	raw, err := os.ReadFile(readmePath)
	if err != nil {
		t.Fatalf("ReadFile failed: %v", err)
	}
	if string(raw) != unformatted {
		t.Errorf("format --stdout modified file on disk")
	}

	// In-place formatting updates the file on disk.
	code, _, stderr = execCLI([]string{"format", readmePath}, "")
	if code != exitOK {
		t.Fatalf("format in-place exit code = %d, want %d (stderr=%q)", code, exitOK, stderr)
	}
	raw, err = os.ReadFile(readmePath)
	if err != nil {
		t.Fatalf("ReadFile failed: %v", err)
	}
	if string(raw) != want {
		t.Errorf("formatted file =\n%q\nwant:\n%q", string(raw), want)
	}
}

func TestAddAndSet_CreateFromScratch(t *testing.T) {
	tmpDir := t.TempDir()
	readmePath := filepath.Join(tmpDir, "new_dir", "README.fuchsia")

	if code, _, stderr := execCLI([]string{"set", "Name", "main_pkg", readmePath}, ""); code != exitOK {
		t.Fatalf("set failed (code=%d): %s", code, stderr)
	}
	if code, _, stderr := execCLI([]string{"add", "License File", "LICENSE", readmePath}, ""); code != exitOK {
		t.Fatalf("add failed (code=%d): %s", code, stderr)
	}
	if code, _, stderr := execCLI([]string{"add", "License File", "NOTICE", readmePath}, ""); code != exitOK {
		t.Fatalf("second add failed (code=%d): %s", code, stderr)
	}

	content, err := os.ReadFile(readmePath)
	if err != nil {
		t.Fatalf("failed to read created readme: %v", err)
	}

	strContent := string(content)
	if !strings.Contains(strContent, "Name: main_pkg") {
		t.Errorf("expected content to contain Name: main_pkg, got %q", strContent)
	}
	if !strings.Contains(strContent, "License File: LICENSE") || !strings.Contains(strContent, "License File: NOTICE") {
		t.Errorf("expected content to contain both LICENSE and NOTICE, got %q", strContent)
	}
}

func TestSetAddGet_BlockOption(t *testing.T) {
	tmpDir := t.TempDir()
	readmePath := filepath.Join(tmpDir, "README.fuchsia")

	steps := [][]string{
		{"set", "--block=0", "Name", "first_project", readmePath},
		{"add", "--block=0", "License", "MIT", readmePath},
		{"set", "--block=1", "Name", "second_project", readmePath},
		{"set", "--block=1", "Location", "vendor/second", readmePath},
		{"add", "--block=second_project", "License File", "SECOND_LICENSE", readmePath},
	}
	for _, step := range steps {
		if code, _, stderr := execCLI(step, ""); code != exitOK {
			t.Fatalf("command %v failed (code=%d): %s", step, code, stderr)
		}
	}

	content, err := os.ReadFile(readmePath)
	if err != nil {
		t.Fatalf("failed to read multi-block readme: %v", err)
	}
	strContent := string(content)
	if !strings.Contains(strContent, "Name: first_project") || !strings.Contains(strContent, "Name: second_project") {
		t.Errorf("expected both project names in content, got: %q", strContent)
	}
	if !strings.Contains(strContent, "-------------------- DEPENDENCY DIVIDER --------------------") {
		t.Errorf("expected dependency divider in content, got: %q", strContent)
	}
	if !strings.Contains(strContent, "Location: vendor/second") {
		t.Errorf("expected Location in second project, got: %q", strContent)
	}

	code, stdout, stderr := execCLI([]string{"get", "--block=1", "Location", readmePath}, "")
	if code != exitOK {
		t.Fatalf("get --block=1 failed (code=%d): %s", code, stderr)
	}
	if strings.TrimSpace(stdout) != "vendor/second" {
		t.Errorf("get --block=1 Location = %q, want %q", strings.TrimSpace(stdout), "vendor/second")
	}
}

func TestRepoRelativePathResolution(t *testing.T) {
	tmpRoot := t.TempDir()
	projDir := filepath.Join(tmpRoot, "third_party", "sample")
	if err := os.MkdirAll(projDir, 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(projDir, "README.fuchsia"), []byte("Name: sample_pkg\nURL: https://example.com\nRevision: 12345\nSecurity Critical: no\n"), 0644); err != nil {
		t.Fatal(err)
	}

	policyDir := filepath.Join(tmpRoot, "tools", "check-licenses", "assets", "configs", "policy_exceptions", "AllProjectsMustHaveALicense")
	if err := os.MkdirAll(policyDir, 0755); err != nil {
		t.Fatal(err)
	}
	policyJSON := `{
  "policy_exceptions": {
    "AllProjectsMustHaveALicense": [
      {
        "bug": "12345",
        "description": "test",
        "paths": ["third_party/sample"]
      }
    ]
  }
}`
	if err := os.WriteFile(filepath.Join(policyDir, "sample.json"), []byte(policyJSON), 0644); err != nil {
		t.Fatal(err)
	}

	t.Run("explicit_options_fuchsia_dir", func(t *testing.T) {
		code, stdout, stderr := execCLI([]string{"get", "Name", "//third_party/sample/README.fuchsia"}, tmpRoot)
		if code != exitOK {
			t.Fatalf("get // path failed (code=%d): %s", code, stderr)
		}
		if strings.TrimSpace(stdout) != "sample_pkg" {
			t.Errorf("get Name = %q, want %q", strings.TrimSpace(stdout), "sample_pkg")
		}
	})

	t.Run("env_fallback_fuchsia_dir", func(t *testing.T) {
		t.Setenv("FUCHSIA_DIR", tmpRoot)
		code, stdout, stderr := execCLI([]string{"get", "Name", "//third_party/sample/README.fuchsia"}, "")
		if code != exitOK {
			t.Fatalf("get // path with FUCHSIA_DIR env failed (code=%d): %s", code, stderr)
		}
		if strings.TrimSpace(stdout) != "sample_pkg" {
			t.Errorf("get Name = %q, want %q", strings.TrimSpace(stdout), "sample_pkg")
		}
	})

	t.Run("relative_fuchsia_dir", func(t *testing.T) {
		cwd, err := os.Getwd()
		if err != nil {
			t.Fatal(err)
		}
		relRoot, err := filepath.Rel(cwd, tmpRoot)
		if err != nil {
			t.Skipf("cannot compute relative path to %q from %q: %v", tmpRoot, cwd, err)
		}
		code, _, stderr := execCLI([]string{"validate", "//third_party/sample/README.fuchsia"}, relRoot)
		if code != exitOK {
			t.Fatalf("validate // path with relative fuchsiaDir %q failed (code=%d): %s", relRoot, code, stderr)
		}
	})
}

func TestValidate_FindingsFile(t *testing.T) {
	tmpDir := t.TempDir()
	readmePath := filepath.Join(tmpDir, "README.fuchsia")
	findingsPath := filepath.Join(tmpDir, "findings.json")

	content := `Name: test_lib
URL: https://example.com
Revision: 12345
Security Critical: false
License: MIT
License File: LICENSE
`
	if err := os.WriteFile(readmePath, []byte(content), 0644); err != nil {
		t.Fatalf("failed to write test file: %v", err)
	}
	if err := os.WriteFile(filepath.Join(tmpDir, "LICENSE"), []byte("MIT License"), 0644); err != nil {
		t.Fatalf("failed to write license file: %v", err)
	}

	code, _, _ := execCLI([]string{"validate", "--findings_file", findingsPath, readmePath}, "")
	if code != exitError {
		t.Fatalf("validate exit code = %d, want %d", code, exitError)
	}

	data, err := os.ReadFile(findingsPath)
	if err != nil {
		t.Fatalf("failed to read findings file: %v", err)
	}

	var findings []readme_fuchsia.Finding
	if err := json.Unmarshal(data, &findings); err != nil {
		t.Fatalf("failed to unmarshal findings JSON: %v", err)
	}
	if len(findings) != 1 {
		t.Fatalf("expected 1 finding, got %d: %+v", len(findings), findings)
	}

	f := findings[0]
	if f.Code != readme_fuchsia.FindingCodeInvalidSecurityCritical {
		t.Errorf("finding code = %q, want %q", f.Code, readme_fuchsia.FindingCodeInvalidSecurityCritical)
	}
	if f.Line != 4 || f.EndLine != 4 {
		t.Errorf("expected finding on line 4, got %d-%d", f.Line, f.EndLine)
	}
	if len(f.Replacements) == 0 || f.Replacements[0] != "Security Critical: no" {
		t.Errorf("expected replacement 'Security Critical: no', got %v", f.Replacements)
	}
	if f.Level != "error" {
		t.Errorf("expected level 'error', got %q", f.Level)
	}
}

func TestValidate_PolicyExceptionAllowsMissingLicense(t *testing.T) {
	tmpRoot := t.TempDir()

	policyDir := filepath.Join(tmpRoot, "tools", "check-licenses", "assets", "configs", "policy_exceptions", "AllProjectsMustHaveALicense")
	if err := os.MkdirAll(policyDir, 0755); err != nil {
		t.Fatal(err)
	}
	policyJSON := `{
  "policy_exceptions": {
    "AllProjectsMustHaveALicense": [
      {
        "bug": "12345",
        "description": "test",
        "paths": [
          "third_party/exempt_proj",
          "third_party/virtual_exempt"
        ]
      }
    ]
  }
}`
	if err := os.WriteFile(filepath.Join(policyDir, "exempt.json"), []byte(policyJSON), 0644); err != nil {
		t.Fatal(err)
	}

	readmeContent := `Name: exempt_proj
URL: https://example.com
Revision: 12345
Security Critical: no
Description: Exempt project
`

	// 1. In-tree README.fuchsia without License / License File.
	inTreeReadme := filepath.Join(tmpRoot, "third_party", "exempt_proj", "README.fuchsia")
	if err := os.MkdirAll(filepath.Dir(inTreeReadme), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(inTreeReadme, []byte(readmeContent), 0644); err != nil {
		t.Fatal(err)
	}
	if code, _, stderr := execCLI([]string{"validate", inTreeReadme}, tmpRoot); code != exitOK {
		t.Errorf("expected in-tree exempt project to pass, got code=%d stderr=%q", code, stderr)
	}

	// 2. Virtual README.fuchsia without License / License File.
	virtualReadme := filepath.Join(tmpRoot, "tools", "check-licenses", "assets", "readmes", "third_party", "virtual_exempt", "README.fuchsia")
	if err := os.MkdirAll(filepath.Dir(virtualReadme), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(virtualReadme, []byte(readmeContent), 0644); err != nil {
		t.Fatal(err)
	}
	if code, _, stderr := execCLI([]string{"validate", virtualReadme}, tmpRoot); code != exitOK {
		t.Errorf("expected virtual exempt project to pass, got code=%d stderr=%q", code, stderr)
	}

	// 3. Vendor virtual README.fuchsia with FUCHSIA_DIR unset (discovered via config.json walk).
	t.Setenv("FUCHSIA_DIR", "")
	if err := os.WriteFile(filepath.Join(tmpRoot, "tools", "check-licenses", "config.json"), []byte("{}"), 0644); err != nil {
		t.Fatal(err)
	}
	vendorPolicyDir := filepath.Join(tmpRoot, "vendor", "example", "tools", "check-licenses", "assets", "configs", "policy_exceptions", "AllProjectsMustHaveALicense")
	if err := os.MkdirAll(vendorPolicyDir, 0755); err != nil {
		t.Fatal(err)
	}
	vendorPolicyJSON := `{
  "policy_exceptions": {
    "AllProjectsMustHaveALicense": [
      {
        "bug": "67890",
        "description": "vendor test",
        "paths": [
          "//vendor/example/exempt_vendor"
        ]
      }
    ]
  }
}`
	if err := os.WriteFile(filepath.Join(vendorPolicyDir, "vendor_exempt.json"), []byte(vendorPolicyJSON), 0644); err != nil {
		t.Fatal(err)
	}
	vendorVirtualReadme := filepath.Join(tmpRoot, "vendor", "example", "tools", "check-licenses", "assets", "readmes", "vendor", "example", "exempt_vendor", "README.fuchsia")
	if err := os.MkdirAll(filepath.Dir(vendorVirtualReadme), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(vendorVirtualReadme, []byte(readmeContent), 0644); err != nil {
		t.Fatal(err)
	}
	if code, _, stderr := execCLI([]string{"validate", vendorVirtualReadme}, ""); code != exitOK {
		t.Errorf("expected vendor virtual exempt project to pass, got code=%d stderr=%q", code, stderr)
	}

	// 4. Non-exempt project must still fail validation.
	nonExemptReadme := filepath.Join(tmpRoot, "third_party", "non_exempt_proj", "README.fuchsia")
	if err := os.MkdirAll(filepath.Dir(nonExemptReadme), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(nonExemptReadme, []byte(readmeContent), 0644); err != nil {
		t.Fatal(err)
	}
	if code, _, _ := execCLI([]string{"validate", nonExemptReadme}, tmpRoot); code != exitError {
		t.Errorf("expected non-exempt project to fail with code=%d, got %d", exitError, code)
	}
}

func TestCommandSpecs(t *testing.T) {
	specs := commandSpecs()
	byName := make(map[string]commandSpec, len(specs))
	for _, s := range specs {
		byName[s.name] = s
	}

	for _, want := range []string{"validate", "format", "get", "set", "add", "help"} {
		spec, ok := byName[want]
		if !ok {
			t.Errorf("commandSpecs() missing subcommand %q", want)
			continue
		}
		if spec.usage == "" {
			t.Errorf("commandSpecs()[%q].usage is empty", want)
		}
	}

	code, stdout, stderr := execCLI([]string{"help"}, "")
	if code != exitOK {
		t.Fatalf("help exit code = %d, want %d (stderr=%q)", code, exitOK, stderr)
	}
	for _, s := range specs {
		if !strings.Contains(stdout, "  "+s.usage+"\n") {
			t.Errorf("help output missing usage line %q:\n%s", s.usage, stdout)
		}
	}
}
