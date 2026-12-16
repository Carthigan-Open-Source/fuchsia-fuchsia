// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"github.com/google/subcommands"

	"go.fuchsia.dev/fuchsia/tools/check-licenses/config"
)

type AllowlistCommand struct {
	fuchsiaDir string
}

func (*AllowlistCommand) Name() string     { return "allowlist" }
func (*AllowlistCommand) Synopsis() string { return "Manage allowed licenses." }
func (*AllowlistCommand) Usage() string {
	return `allowlist SUBCOMMAND [options]:
  Manage allowed licenses.

  Subcommands:
    add   Add a new allowed license entry.
`
}

func (c *AllowlistCommand) SetFlags(f *flag.FlagSet) {
	f.StringVar(&c.fuchsiaDir, "fuchsia_dir", os.Getenv("FUCHSIA_DIR"), "Location of the fuchsia root directory.")
}

func (c *AllowlistCommand) Execute(ctx context.Context, f *flag.FlagSet, _ ...interface{}) subcommands.ExitStatus {
	subFlags := flag.NewFlagSet("allowlist", flag.ContinueOnError)
	if err := subFlags.Parse(f.Args()); err != nil {
		return subcommands.ExitUsageError
	}
	subCommander := subcommands.NewCommander(subFlags, "allowlist")
	subCommander.Register(&AllowlistAddCommand{fuchsiaDir: c.fuchsiaDir}, "")
	return subCommander.Execute(ctx)
}

type AllowlistAddCommand struct {
	fuchsiaDir  string
	bug         string
	description string
}

func (*AllowlistAddCommand) Name() string     { return "add" }
func (*AllowlistAddCommand) Synopsis() string { return "Add an allowed license entry." }
func (*AllowlistAddCommand) Usage() string {
	return `add -bug OSRB_BUG_ID [-desc DESCRIPTION] LICENSE_NAME PROJECT_PATH:
  Adds an OSRB-approved license allowlist entry for the given project path.

  Prerequisites:
    You must obtain OSRB approval (component 1477857) BEFORE running this
    command or adding files under assets/configs/allowed_licenses/.
    Do NOT pass a general feature or bringup bug ID.
    OSRB template: https://issuetracker.google.com/issues/new?component=1477857&template=1911599

  Flags:
    -bug  Approved OSRB bug ID (Mandatory; must not be a feature/bringup bug).
    -desc Optional description summarizing the OSRB approval.

  Examples:
    fx check-licenses allowlist add -bug 123456789 -desc "OSRB-approved host tool" GPL-2.0 vendor/foo
`
}

func (c *AllowlistAddCommand) SetFlags(f *flag.FlagSet) {
	f.StringVar(&c.bug, "bug", "", "Approved OSRB bug ID tracking this allowlist entry (Mandatory; must not be a feature/bringup bug).")
	f.StringVar(&c.description, "desc", "Auto-generated allowlist entry", "Optional description summarizing the OSRB approval.")
}

func (c *AllowlistAddCommand) Execute(ctx context.Context, f *flag.FlagSet, _ ...interface{}) subcommands.ExitStatus {
	cmdStr, misplacedFlags := ReconstructCommand("allowlist add", f.Args(), []string{"LICENSE_NAME", "PROJECT_PATH"}, c.bug, c.description)
	if misplacedFlags || f.NArg() != 2 {
		if misplacedFlags {
			fmt.Fprintln(os.Stderr, "❌ Error: Flags (like -bug or -desc) must be placed BEFORE positional arguments.")
		} else {
			fmt.Fprintln(os.Stderr, "❌ Error: Invalid number of arguments.")
		}
		fmt.Fprintf(os.Stderr, "Try running this copy-pasteable command instead:\n    %s\n\n", cmdStr)
		return subcommands.ExitUsageError
	}

	c.bug = strings.TrimSpace(c.bug)
	if err := config.ValidateBugID(c.bug); err != nil {
		fmt.Fprintf(os.Stderr, "Error: invalid -bug flag (%v); must be an approved OSRB bug ID (component 1477857).\n", err)
		return subcommands.ExitUsageError
	}

	licenseName := f.Arg(0)
	projectPath := filepath.Clean(f.Arg(1))

	if _, err := AddAllowlistEntry(c.fuchsiaDir, licenseName, projectPath, c.bug, c.description); err != nil {
		fmt.Fprintf(os.Stderr, "Error: %v\n", err)
		return subcommands.ExitFailure
	}

	return subcommands.ExitSuccess
}

// AddAllowlistEntry adds an allowed license exception for the governing enclosing project root of a path.
func AddAllowlistEntry(fuchsiaDir, licenseName, projectPath, bug, description string) (string, error) {
	ic, err := LoadInputContext(fuchsiaDir, projectPath)
	if err != nil {
		return "", fmt.Errorf("failed to load input context: %w", err)
	}

	projectRoot, err := ic.ResolveProjectRoot(projectPath)
	if err != nil {
		projectRoot = filepath.Join(ic.FuchsiaDir, filepath.Clean(projectPath))
	}

	relProjectRoot, err := filepath.Rel(ic.FuchsiaDir, projectRoot)
	if err != nil {
		relProjectRoot = projectRoot
	}

	// Check if this project already has an exception for this license
	if list, ok := ic.Config.Validate.AllowedLicenses[licenseName]; ok {
		if _, exists := list[relProjectRoot]; exists {
			fmt.Printf("Project '%s' already has an allowlist entry for '%s'. Nothing to do.\n", relProjectRoot, licenseName)
			return "", nil
		}
	}

	destFile, err := ic.Config.AddAllowlistEntry(relProjectRoot, licenseName, bug, description)
	if err != nil {
		return "", err
	}

	fmt.Printf("✅ Added Allowlist Entry:\n")
	fmt.Printf("  - License: %s\n", licenseName)
	fmt.Printf("  - Project: %s\n", relProjectRoot)
	fmt.Printf("  - Bug:     %s\n", bug)
	fmt.Printf("  - File:    %s\n\n", destFile)

	return destFile, nil
}
