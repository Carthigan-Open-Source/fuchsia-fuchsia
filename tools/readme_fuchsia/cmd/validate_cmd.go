// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"path/filepath"

	"go.fuchsia.dev/fuchsia/tools/readme_fuchsia"
)

const validateUsage = "validate [--project-root <dir>] [--allow-missing-license] [--findings-file <path>] <path/to/README.fuchsia>"

type validateFlags struct {
	fs                  *flag.FlagSet
	projectRoot         *string
	allowMissingLicense *bool
	findingsFile        *string
}

func newValidateFlagSet(stderr io.Writer) validateFlags {
	fs := flag.NewFlagSet("validate", flag.ContinueOnError)
	fs.SetOutput(stderr)
	projectRoot := fs.String("project-root", "", "Optional override for the project's physical location")
	allowMissingLicense := fs.Bool("allow-missing-license", false, "Allow missing license/license file")
	findingsFile := fs.String("findings_file", "", "Optional path to write structured JSON findings")
	fs.StringVar(findingsFile, "findings-file", "", "Alias for -findings_file")
	return validateFlags{
		fs:                  fs,
		projectRoot:         projectRoot,
		allowMissingLicense: allowMissingLicense,
		findingsFile:        findingsFile,
	}
}

func runValidate(args []string, opts options) error {
	vf := newValidateFlagSet(opts.stderr)
	if err := parseFlags(vf.fs, args); err != nil {
		return err
	}

	if vf.fs.NArg() != 1 {
		return usageErrorf("usage: %s", validateUsage)
	}

	readmePath := resolveReadmePath(vf.fs.Arg(0), opts.fuchsiaDir)

	readmes, err := readme_fuchsia.ParseFile(readmePath)
	if err != nil {
		return fmt.Errorf("failed to parse %s: %w", readmePath, err)
	}

	errs := readme_fuchsia.ValidateWithOptions(readmes, readme_fuchsia.ValidateOptions{
		ProjectRoot:         *vf.projectRoot,
		FuchsiaDir:          opts.fuchsiaDir,
		AllowMissingLicense: *vf.allowMissingLicense,
	})

	if *vf.findingsFile != "" {
		if err := writeFindingsFile(*vf.findingsFile, readmePath, errs); err != nil {
			return err
		}
	}

	if len(errs) > 0 {
		fmt.Fprintf(opts.stderr, "validation failed for %s\n", readmePath)
		for _, err := range errs {
			fmt.Fprintf(opts.stderr, "Error: %v\n", err)
		}
		return silentError
	}

	fmt.Fprintf(opts.stdout, "Validation passed for %s\n", readmePath)
	return nil
}

func writeFindingsFile(findingsPath, readmePath string, errs []error) error {
	findings := []readme_fuchsia.Finding{}
	for _, err := range errs {
		if f, ok := err.(readme_fuchsia.Finding); ok {
			if f.FilePath == "" {
				f.FilePath = readmePath
			}
			findings = append(findings, f)
		} else {
			findings = append(findings, readme_fuchsia.Finding{
				FilePath: readmePath,
				Level:    "error",
				Message:  err.Error(),
			})
		}
	}

	data, marshalErr := json.MarshalIndent(findings, "", "  ")
	if marshalErr != nil {
		return fmt.Errorf("failed to marshal findings: %w", marshalErr)
	}
	if dir := filepath.Dir(findingsPath); dir != "" && dir != "." {
		if err := os.MkdirAll(dir, 0755); err != nil {
			return fmt.Errorf("failed to create directory for findings file: %w", err)
		}
	}
	if err := os.WriteFile(findingsPath, append(data, '\n'), 0644); err != nil {
		return fmt.Errorf("failed to write findings file: %w", err)
	}
	return nil
}
