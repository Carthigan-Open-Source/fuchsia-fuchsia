// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"flag"
	"fmt"
	"io"
	"os"

	"go.fuchsia.dev/fuchsia/tools/readme_fuchsia"
)

const formatUsage = "format [--stdout] [path/to/README.fuchsia]"

type formatFlags struct {
	fs     *flag.FlagSet
	stdout *bool
}

func newFormatFlagSet(stderr io.Writer) formatFlags {
	fs := flag.NewFlagSet("format", flag.ContinueOnError)
	fs.SetOutput(stderr)
	stdout := fs.Bool("stdout", false, "Print formatted content to stdout instead of modifying the file in-place")
	return formatFlags{
		fs:     fs,
		stdout: stdout,
	}
}

func runFormat(args []string, opts options) error {
	ff := newFormatFlagSet(opts.stderr)
	if err := parseFlags(ff.fs, args); err != nil {
		return err
	}

	if ff.fs.NArg() > 1 {
		return usageErrorf("usage: %s", formatUsage)
	}

	readmePath := "README.fuchsia"
	if ff.fs.NArg() == 1 {
		readmePath = ff.fs.Arg(0)
	}
	readmePath = resolveReadmePath(readmePath, opts.fuchsiaDir)

	readmes, err := readme_fuchsia.ParseFile(readmePath)
	if err != nil {
		return fmt.Errorf("failed to parse %s: %w", readmePath, err)
	}

	formatted := readme_fuchsia.Format(readmes)

	if *ff.stdout {
		fmt.Fprint(opts.stdout, formatted)
		return nil
	}

	if err := os.WriteFile(readmePath, []byte(formatted), 0644); err != nil {
		return fmt.Errorf("failed to write formatted content to %s: %w", readmePath, err)
	}

	fmt.Fprintf(opts.stdout, "Formatted %s\n", readmePath)
	return nil
}
