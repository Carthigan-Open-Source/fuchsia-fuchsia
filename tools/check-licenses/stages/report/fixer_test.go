// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package report

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"go.fuchsia.dev/fuchsia/tools/check-licenses/config"
	"go.fuchsia.dev/fuchsia/tools/check-licenses/pipeline"
)

func TestFixerRenderer_CopyrightFix(t *testing.T) {
	tempDir := t.TempDir()
	sourceFile := filepath.Join(tempDir, "main.cc")
	if err := os.WriteFile(sourceFile, []byte("int main() { return 0; }\n"), 0644); err != nil {
		t.Fatalf("Failed to write test source file: %v", err)
	}

	cfg := config.NewMasterConfig(tempDir)
	renderer := NewFixerRenderer(tempDir, cfg)
	errors := []pipeline.ComplianceError{
		{
			CheckName: PolicyCheckAllFuchsiaAuthorSourceFilesMustHaveCopyrightHeaders,
			FilePath:  sourceFile,
		},
	}

	if err := renderer.Run(context.Background(), nil, errors); err != nil {
		t.Fatalf("Expected Run to succeed, got: %v", err)
	}

	content, err := os.ReadFile(sourceFile)
	if err != nil {
		t.Fatalf("Failed to read modified source file: %v", err)
	}

	if !strings.Contains(string(content), "Copyright") || !strings.Contains(string(content), "The Fuchsia Authors") {
		t.Errorf("Expected copyright header to be inserted, got content:\n%s", string(content))
	}

	if len(renderer.FixedCount["Copyright Headers"]) != 1 {
		t.Errorf("Expected 1 fixed copyright header record, got %d", len(renderer.FixedCount["Copyright Headers"]))
	}
}

func TestFixerRenderer_PolicyExceptionFix(t *testing.T) {
	tempDir := t.TempDir()
	cfg := config.NewMasterConfig(tempDir)
	renderer := NewFixerRenderer(tempDir, cfg)

	errors := []pipeline.ComplianceError{
		{
			CheckName: PolicyCheckAllProjectsMustHaveALicense,
			Project:   "src/test/my_project",
		},
	}

	if err := renderer.Run(context.Background(), nil, errors); err != nil {
		t.Fatalf("Expected Run to succeed, got: %v", err)
	}

	if len(renderer.NewConfigFiles) != 1 {
		t.Fatalf("Expected 1 new config file generated, got %d", len(renderer.NewConfigFiles))
	}

	configPath := renderer.NewConfigFiles[0]
	if _, err := os.Stat(configPath); os.IsNotExist(err) {
		t.Errorf("Expected generated config file to exist on disk at %s", configPath)
	}

	content, err := os.ReadFile(configPath)
	if err != nil {
		t.Fatalf("Failed to read generated policy exception config: %v", err)
	}

	if !strings.Contains(string(content), "src/test/my_project") {
		t.Errorf("Expected policy exception file to reference project path, got:\n%s", string(content))
	}
}

func TestFixerRenderer_AllowlistFix(t *testing.T) {
	tempDir := t.TempDir()
	cfg := config.NewMasterConfig(tempDir)
	cfg.Classify.LicenseCategories = map[string]string{
		"GPL-2.0": "Restricted",
	}
	renderer := NewFixerRenderer(tempDir, cfg)

	errors := []pipeline.ComplianceError{
		{
			CheckName: CheckNameAllLicensePatternUsagesMustBeApproved,
			LicenseID: "GPL-2.0",
			Project:   "third_party/some_lib",
		},
	}

	if err := renderer.Run(context.Background(), nil, errors); err != nil {
		t.Fatalf("Expected Run to succeed, got: %v", err)
	}

	if len(renderer.NewConfigFiles) != 1 {
		t.Fatalf("Expected 1 new allowlist config file generated, got %d", len(renderer.NewConfigFiles))
	}

	configPath := renderer.NewConfigFiles[0]
	if _, err := os.Stat(configPath); os.IsNotExist(err) {
		t.Errorf("Expected generated allowlist config file to exist on disk at %s", configPath)
	}

	content, err := os.ReadFile(configPath)
	if err != nil {
		t.Fatalf("Failed to read generated allowlist config: %v", err)
	}

	if !strings.Contains(string(content), "GPL-2.0") || !strings.Contains(string(content), "third_party/some_lib") {
		t.Errorf("Expected allowlist config file to reference license and project, got:\n%s", string(content))
	}
}

func captureStdout(t *testing.T, fn func()) string {
	t.Helper()
	oldStdout := os.Stdout
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatalf("os.Pipe() failed: %v", err)
	}
	os.Stdout = w
	fn()
	w.Close()
	os.Stdout = oldStdout
	var buf bytes.Buffer
	_, _ = buf.ReadFrom(r)
	return buf.String()
}

func TestFixerRenderer_PrintSummary_SeparatesAllowlistAndPolicyExceptions(t *testing.T) {
	tempDir := t.TempDir()

	t.Run("policy exceptions only", func(t *testing.T) {
		r := NewFixerRenderer(tempDir, config.NewMasterConfig(tempDir))
		r.FixedCount["Policy Exceptions (Missing License)"] = []string{"third_party/foo"}
		policyFile := filepath.Join(tempDir, "tools", "check-licenses", "assets", "configs", "policy_exceptions", "AllProjectsMustHaveALicense", "foo.json")
		r.NewPolicyExceptionFiles = []string{policyFile}
		out := captureStdout(t, r.PrintSummary)
		if !strings.Contains(out, "Policy exceptions for unrecognized or missing licenses") {
			t.Errorf("expected policy-exception warning, got:\n%s", out)
		}
		if strings.Contains(out, "Allowlist entries require OSRB approval") {
			t.Errorf("did not expect allowlist-only warning when only policy exceptions were created, got:\n%s", out)
		}
		if !strings.Contains(out, "AllProjectsMustHaveALicense/foo.json") {
			t.Errorf("expected policy file path in summary, got:\n%s", out)
		}
	})

	t.Run("allowlist only", func(t *testing.T) {
		r := NewFixerRenderer(tempDir, config.NewMasterConfig(tempDir))
		r.FixedCount["Allowlist Entries (GPL-2.0)"] = []string{"third_party/bar"}
		allowFile := filepath.Join(tempDir, "tools", "check-licenses", "assets", "configs", "allowed_licenses", "Restricted", "GPL-2.0", "bar.json")
		r.NewAllowlistFiles = []string{allowFile}
		out := captureStdout(t, r.PrintSummary)
		if !strings.Contains(out, "Allowlist entries require OSRB approval") {
			t.Errorf("expected allowlist OSRB warning, got:\n%s", out)
		}
		if strings.Contains(out, "Policy exceptions for unrecognized or missing licenses") {
			t.Errorf("did not expect policy-exception warning when only allowlists were created, got:\n%s", out)
		}
		if !strings.Contains(out, "GPL-2.0/bar.json") {
			t.Errorf("expected allowlist file path in summary, got:\n%s", out)
		}
	})

	t.Run("both allowlist and policy exceptions", func(t *testing.T) {
		r := NewFixerRenderer(tempDir, config.NewMasterConfig(tempDir))
		r.FixedCount["Allowlist Entries (GPL-2.0)"] = []string{"third_party/bar"}
		r.FixedCount["Policy Exceptions (Missing License)"] = []string{"third_party/foo"}
		r.NewAllowlistFiles = []string{filepath.Join(tempDir, "allow.json")}
		r.NewPolicyExceptionFiles = []string{filepath.Join(tempDir, "policy.json")}
		out := captureStdout(t, r.PrintSummary)
		for _, want := range []string{
			"Allowlist entries require OSRB approval",
			"Policy exceptions for unrecognized or missing licenses",
			"allow.json",
			"policy.json",
		} {
			if !strings.Contains(out, want) {
				t.Errorf("expected summary to contain %q, got:\n%s", want, out)
			}
		}
	})
}
