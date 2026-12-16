// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package readme_fuchsia

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

const docURL = "https://fuchsia.dev/fuchsia-src/development/source_code/third-party-metadata"

// ValidateOptions configures single-file validation behavior and lets callers
// inject workspace and policy-exception seams instead of relying on ambient
// environment variables or repository disk walks.
type ValidateOptions struct {
	// ProjectRoot overrides the physical directory used to resolve relative
	// file paths. When empty, ValidateWithOptions derives it from each block's
	// FilePath.
	ProjectRoot string

	// FuchsiaDir overrides the Fuchsia checkout root used for virtual README
	// mapping, remediation path formatting, and default policy-exception
	// discovery. When empty, ValidateWithOptions falls back to FindFuchsiaDir.
	FuchsiaDir string

	// AllowMissingLicense suppresses FindingCodeMissingLicense and
	// FindingCodeMissingLicenseFile findings for all blocks.
	AllowMissingLicense bool

	// HasMissingLicenseException reports whether a logical repo-relative
	// project path (for example "third_party/foo") is exempt from the
	// AllProjectsMustHaveALicense policy. When nil, ValidateWithOptions checks
	// on-disk policy exception configs under the resolved Fuchsia checkout.
	HasMissingLicenseException func(relProjectPath string) bool
}

// Validate checks if the README.fuchsia file structures contain all required fields
// and no unknown fields. It also verifies that referenced paths exist on disk.
func Validate(projectRoot string, readmes []*Readme) []error {
	return ValidateWithOptions(readmes, ValidateOptions{
		ProjectRoot: projectRoot,
	})
}

// ValidateWithOptions validates readmes using explicit configuration options.
func ValidateWithOptions(readmes []*Readme, opts ValidateOptions) []error {
	var errs []error
	baseDir := opts.ProjectRoot
	fuchsiaDir := opts.FuchsiaDir
	if fuchsiaDir != "" {
		if abs, err := filepath.Abs(fuchsiaDir); err == nil {
			fuchsiaDir = abs
		}
	}

	for i, r := range readmes {
		filePath := r.FilePath
		defaultSpan := r.BlockSpan
		if defaultSpan.StartLine == 0 {
			defaultSpan = LineSpan{StartLine: 1, EndLine: 1}
		}

		getSpan := func(key string) LineSpan {
			if r.Spans != nil {
				if s, ok := r.Spans[key]; ok && s.StartLine > 0 {
					return s
				}
			}
			return defaultSpan
		}

		addFinding := func(code FindingCode, msg string, span LineSpan, replacements ...string) {
			if span.StartLine == 0 {
				span = defaultSpan
			}
			errs = append(errs, Finding{
				Code:         code,
				FilePath:     filePath,
				Line:         span.StartLine,
				EndLine:      span.EndLine,
				Level:        "error",
				Message:      msg,
				Replacements: replacements,
			})
		}

		blockBaseDir := resolveProjectRoot(baseDir, filePath, fuchsiaDir)
		var currentDir string
		if i == 0 {
			currentDir = blockBaseDir
		} else {
			if r.Location != "" {
				currentDir = filepath.Join(blockBaseDir, r.Location)
				if _, err := os.Stat(currentDir); os.IsNotExist(err) {
					addFinding(FindingCodeMissingLocationDir, fmt.Sprintf("[%d]: 'Location' directory does not exist: %s (%s)", i+1, r.Location, docURL), getSpan("Location"))
				}
			} else {
				currentDir = blockBaseDir // Fallback
			}
		}

		// Check 1: Unknown fields
		for _, uf := range r.UnknownFields {
			addFinding(FindingCodeUnknownField, fmt.Sprintf("[%d]: Found unknown/invalid fields: [{Key:%s Value:%s}] (%s#syntax)", i+1, uf.Key, uf.Value, docURL), uf.Span)
		}

		// Check 2: Required Fields
		if r.Name == "" {
			addFinding(FindingCodeMissingName, fmt.Sprintf("[%d]: Missing required field 'Name' (%s#name)", i+1, docURL), defaultSpan)
		}

		if r.FirstParty != "" && r.FirstParty != "yes" && r.FirstParty != "no" {
			var repl []string
			if strings.EqualFold(r.FirstParty, "true") {
				repl = []string{"First Party: yes"}
			} else if strings.EqualFold(r.FirstParty, "false") {
				repl = []string{"First Party: no"}
			}
			addFinding(FindingCodeInvalidFirstParty, fmt.Sprintf("[%d]: Field 'First Party' has an unknown value. Required 'yes' or 'no', got %q (%s)", i+1, r.FirstParty, docURL), getSpan("First Party"), repl...)
		}

		projPath := formatProjectPath(currentDir, filePath, fuchsiaDir)

		if r.FirstParty != "yes" {
			hasUrlAndRev := r.URL != "" && r.Revision != ""
			hasCpeAndVer := r.CPEPrefix != "" && r.Version != ""
			if !hasUrlAndRev && !hasCpeAndVer {
				span := defaultSpan
				if r.URL != "" {
					span = getSpan("URL")
				}
				addFinding(FindingCodeMissingProvenance, fmt.Sprintf("[%d]: Missing required fields. Must specify either ('URL' AND 'Revision') OR ('CPEPrefix' AND 'Version') (%s#url)", i+1, docURL), span)
			}

			if r.SecurityCritical == "" {
				addFinding(FindingCodeMissingSecurityCritical, fmt.Sprintf("[%d]: Missing required field 'Security Critical' (%s#security-critical)", i+1, docURL), defaultSpan)
			} else if r.SecurityCritical != "yes" && r.SecurityCritical != "no" {
				var repl []string
				if strings.EqualFold(r.SecurityCritical, "true") {
					repl = []string{"Security Critical: yes"}
				} else if strings.EqualFold(r.SecurityCritical, "false") {
					repl = []string{"Security Critical: no"}
				}
				addFinding(FindingCodeInvalidSecurityCritical, fmt.Sprintf("[%d]: Field 'Security Critical' has an unknown value. Required 'yes' or 'no', got %q (%s#security-critical)", i+1, r.SecurityCritical, docURL), getSpan("Security Critical"), repl...)
			}

			missingLicenseExempt := opts.AllowMissingLicense
			if !missingLicenseExempt {
				if opts.HasMissingLicenseException != nil {
					if projPath != "" && projPath != "<project_path>" {
						missingLicenseExempt = opts.HasMissingLicenseException(projPath)
					}
				} else {
					missingLicenseExempt = hasMissingLicensePolicyException(projPath, currentDir, filePath, fuchsiaDir)
				}
			}

			if !missingLicenseExempt {
				if len(r.Licenses) == 0 {
					addFinding(FindingCodeMissingLicense, fmt.Sprintf(
						"[%d]: Missing required field 'License' (%s#license)\n"+
							"  Remediation: Add 'License: <SPDX-ID>', or if this project legitimately has no license file, omit 'License' and 'License File' and run:\n"+
							"    fx check-licenses policy add -bug BUG_ID AllProjectsMustHaveALicense %s",
						i+1, docURL, projPath), defaultSpan)
				}
				if len(r.LicenseFiles) == 0 {
					addFinding(FindingCodeMissingLicenseFile, fmt.Sprintf(
						"[%d]: Missing required field 'License File'. At least one must be specified. (%s#license-file)\n"+
							"  Remediation: Add 'License File: <path>', or if this project legitimately has no license file, omit 'License' and 'License File' and run:\n"+
							"    fx check-licenses policy add -bug BUG_ID AllProjectsMustHaveALicense %s",
						i+1, docURL, projPath), defaultSpan)
				}
			}
		}

		if i > 0 && r.Location == "" {
			addFinding(FindingCodeMissingLocation, fmt.Sprintf("[%d]: Missing required field 'Location' for sub-project defined after a DEPENDENCY DIVIDER (%s)", i+1, docURL), defaultSpan)
		}

		for _, lf := range r.LicenseFiles {
			filePathOnDisk := filepath.Join(currentDir, lf)
			if _, err := os.Stat(filePathOnDisk); os.IsNotExist(err) {
				addFinding(FindingCodeMissingLicenseFileOnDisk, fmt.Sprintf(
					"[%d]: License File does not exist: %s (%s#license-file)\n"+
						"  Remediation: Verify the path relative to %s, or if this project legitimately has no license file, remove 'License' and 'License File' from README.fuchsia and run:\n"+
						"    fx check-licenses policy add -bug BUG_ID AllProjectsMustHaveALicense %s",
					i+1, filePathOnDisk, docURL, projPath, projPath), getSpan(lf))
			}
		}

		for _, nlf := range r.NonLicenseFiles {
			filePathOnDisk := filepath.Join(currentDir, nlf)
			if _, err := os.Stat(filePathOnDisk); os.IsNotExist(err) {
				addFinding(FindingCodeMissingNonLicenseFile, fmt.Sprintf("[%d]: Non-License File does not exist: %s (%s)", i+1, filePathOnDisk, docURL), getSpan(nlf))
			}
		}

		for _, gnf := range r.GeneratedNoticeFiles {
			noticeDir := currentDir
			if r.FilePath != "" {
				noticeDir = filepath.Dir(r.FilePath)
				if loc := filepath.Clean(r.Location); loc != "" && loc != "." {
					subDir := filepath.Join(noticeDir, loc)
					if stat, err := os.Stat(subDir); err == nil && stat.IsDir() {
						noticeDir = subDir
					}
				}
			}
			filePathOnDisk := filepath.Join(noticeDir, gnf)
			if _, err := os.Stat(filePathOnDisk); os.IsNotExist(err) {
				addFinding(FindingCodeMissingGeneratedNotice, fmt.Sprintf("[%d]: Generated Notice File does not exist: %s (%s#license-file)", i+1, filePathOnDisk, docURL), getSpan(gnf))
			}
		}
	}

	return errs
}

// ResolveProjectRoot returns the physical directory for the project governed by readmePath,
// translating virtual README paths under tools/check-licenses/assets/readmes/ to their logical
// repository directory when projectRoot is empty.
func ResolveProjectRoot(projectRoot, readmePath string) string {
	return resolveProjectRoot(projectRoot, readmePath, "")
}

func stripVirtualReadmePrefix(slashPath string) (string, bool) {
	const virtualRoot = "tools/check-licenses/assets/readmes"
	if idx := strings.Index(slashPath, virtualRoot+"/"); idx != -1 {
		return slashPath[idx+len(virtualRoot)+1:], true
	}
	if slashPath == virtualRoot || strings.HasSuffix(slashPath, "/"+virtualRoot) {
		return "", true
	}
	return slashPath, false
}

func resolveProjectRoot(projectRoot, readmePath, fuchsiaDir string) string {
	if projectRoot != "" {
		return projectRoot
	}
	if readmePath == "" {
		return ""
	}
	root := filepath.Dir(readmePath)
	dir := filepath.ToSlash(filepath.Clean(root))
	if rel, ok := stripVirtualReadmePrefix(dir); ok {
		root = filepath.FromSlash(rel)
		if fuchsiaDir == "" {
			fuchsiaDir = FindFuchsiaDir(readmePath)
		}
		if fuchsiaDir != "" {
			root = filepath.Join(fuchsiaDir, root)
		} else if root == "" {
			root = "."
		}
	}
	return root
}

// FindFuchsiaDir locates the Fuchsia workspace root from FUCHSIA_DIR or by walking up from candidate paths.
func FindFuchsiaDir(paths ...string) string {
	if env := os.Getenv("FUCHSIA_DIR"); env != "" {
		if abs, err := filepath.Abs(env); err == nil {
			return abs
		}
	}
	candidates := append([]string{}, paths...)
	if cwd, err := os.Getwd(); err == nil {
		candidates = append(candidates, cwd)
	}
	for _, p := range candidates {
		if p == "" {
			continue
		}
		abs, err := filepath.Abs(p)
		if err != nil {
			continue
		}
		for dir := abs; dir != "/" && dir != "."; dir = filepath.Dir(dir) {
			if _, err := os.Stat(filepath.Join(dir, "tools/check-licenses/config.json")); err == nil {
				return dir
			}
		}
	}
	return ""
}

func formatProjectPath(currentDir, readmeFilePath, fuchsiaDir string) string {
	candidate := currentDir
	if candidate == "" || candidate == "." {
		if readmeFilePath != "" {
			candidate = filepath.Dir(readmeFilePath)
		}
	}
	if candidate == "" {
		return "<project_path>"
	}
	slash := filepath.ToSlash(filepath.Clean(candidate))
	slash, isVirtual := stripVirtualReadmePrefix(slash)
	if !isVirtual {
		absPath := slash
		if !filepath.IsAbs(absPath) {
			if resolved, err := filepath.Abs(candidate); err == nil {
				absPath = resolved
			}
		}
		if filepath.IsAbs(absPath) {
			if fuchsiaDir == "" {
				fuchsiaDir = FindFuchsiaDir(absPath, readmeFilePath)
			}
			if fuchsiaDir != "" {
				if rel, err := filepath.Rel(fuchsiaDir, absPath); err == nil && rel != ".." && !strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
					slash, _ = stripVirtualReadmePrefix(filepath.ToSlash(rel))
				}
			}
		}
	}
	slash = strings.TrimPrefix(slash, "./")
	if slash == "" || slash == "." {
		return "<project_path>"
	}
	return slash
}

func hasMissingLicensePolicyException(relProj, currentDir, readmePath, fuchsiaDir string) bool {
	if relProj == "" || relProj == "<project_path>" {
		return false
	}
	if fuchsiaDir == "" {
		fuchsiaDir = FindFuchsiaDir(readmePath, currentDir)
	}
	if fuchsiaDir == "" {
		return false
	}

	var exceptionDirs []string
	pubDir := filepath.Join(fuchsiaDir, "tools/check-licenses/assets/configs/policy_exceptions/AllProjectsMustHaveALicense")
	if info, err := os.Stat(pubDir); err == nil && info.IsDir() {
		exceptionDirs = append(exceptionDirs, pubDir)
	}
	if matches, err := filepath.Glob(filepath.Join(fuchsiaDir, "vendor/*/tools/check-licenses/assets/configs/policy_exceptions/AllProjectsMustHaveALicense")); err == nil {
		exceptionDirs = append(exceptionDirs, matches...)
	}

	type policyConfig struct {
		PolicyExceptions map[string][]struct {
			Paths []string `json:"paths"`
		} `json:"policy_exceptions"`
	}

	for _, dir := range exceptionDirs {
		entries, err := os.ReadDir(dir)
		if err != nil {
			continue
		}
		for _, entry := range entries {
			if entry.IsDir() || filepath.Ext(entry.Name()) != ".json" {
				continue
			}
			data, err := os.ReadFile(filepath.Join(dir, entry.Name()))
			if err != nil {
				continue
			}
			var cfg policyConfig
			if err := json.Unmarshal(data, &cfg); err != nil {
				continue
			}
			for _, item := range cfg.PolicyExceptions["AllProjectsMustHaveALicense"] {
				for _, p := range item.Paths {
					cleanP := filepath.ToSlash(filepath.Clean(strings.TrimPrefix(p, "//")))
					if cleanP == relProj {
						return true
					}
				}
			}
		}
	}
	return false
}
