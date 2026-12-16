// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

const (
	exitOK    = 0
	exitError = 1
	exitUsage = 2
)

// options configures CLI execution I/O and environment overrides.
type options struct {
	programName string
	stdout      io.Writer
	stderr      io.Writer

	// fuchsiaDir overrides the FUCHSIA_DIR environment variable for resolving
	// "//"-prefixed paths and workspace metadata. When empty, execute falls
	// back to os.Getenv("FUCHSIA_DIR").
	fuchsiaDir string
}

// commandSpec describes a registered CLI subcommand and its supported flags.
type commandSpec struct {
	name  string
	usage string
	flags []string
}

type commandDef struct {
	name      string
	usage     string
	flagNames func() []string
	run       func(args []string, opts options) error
}

// usageError indicates invalid CLI arguments, flags, or command usage.
type usageError struct {
	err error
}

func (e *usageError) Error() string {
	if e == nil || e.err == nil {
		return ""
	}
	return e.err.Error()
}

func (e *usageError) Unwrap() error {
	if e == nil {
		return nil
	}
	return e.err
}

func usageErrorf(format string, args ...any) error {
	return &usageError{err: fmt.Errorf(format, args...)}
}

var silentError = errors.New("")

func main() {
	programName := "readme_fuchsia"
	if len(os.Args) > 0 && os.Args[0] != "" {
		programName = os.Args[0]
	}
	var args []string
	if len(os.Args) > 1 {
		args = os.Args[1:]
	}
	os.Exit(execute(args, options{
		programName: programName,
		stdout:      os.Stdout,
		stderr:      os.Stderr,
	}))
}

func commands() []commandDef {
	return []commandDef{
		{
			name:      "validate",
			usage:     validateUsage,
			flagNames: func() []string { return flagSetNames(newValidateFlagSet(io.Discard).fs) },
			run:       runValidate,
		},
		{
			name:      "format",
			usage:     formatUsage,
			flagNames: func() []string { return flagSetNames(newFormatFlagSet(io.Discard).fs) },
			run:       runFormat,
		},
		{
			name:      "get",
			usage:     getUsage,
			flagNames: func() []string { return flagSetNames(newBlockFlagSet("get", io.Discard).fs) },
			run:       runGet,
		},
		{
			name:      "set",
			usage:     setUsage,
			flagNames: func() []string { return flagSetNames(newBlockFlagSet("set", io.Discard).fs) },
			run:       runSet,
		},
		{
			name:      "add",
			usage:     addUsage,
			flagNames: func() []string { return flagSetNames(newBlockFlagSet("add", io.Discard).fs) },
			run:       runAdd,
		},
		{
			name:      "help",
			usage:     "help",
			flagNames: func() []string { return nil },
			run: func(_ []string, opts options) error {
				printUsage(opts.stdout, opts.programName)
				return nil
			},
		},
	}
}

// commandSpecs returns the sorted-flag metadata for every supported subcommand.
func commandSpecs() []commandSpec {
	defs := commands()
	specs := make([]commandSpec, 0, len(defs))
	for _, d := range defs {
		specs = append(specs, commandSpec{
			name:  d.name,
			usage: d.usage,
			flags: d.flagNames(),
		})
	}
	return specs
}

func flagSetNames(fs *flag.FlagSet) []string {
	var names []string
	fs.VisitAll(func(f *flag.Flag) {
		names = append(names, f.Name)
	})
	sort.Strings(names)
	return names
}

func normalizeOptions(opts options) options {
	if opts.programName == "" {
		opts.programName = "readme_fuchsia"
	}
	if opts.stdout == nil {
		opts.stdout = os.Stdout
	}
	if opts.stderr == nil {
		opts.stderr = os.Stderr
	}
	if opts.fuchsiaDir == "" {
		opts.fuchsiaDir = os.Getenv("FUCHSIA_DIR")
	}
	if opts.fuchsiaDir != "" {
		if abs, err := filepath.Abs(opts.fuchsiaDir); err == nil {
			opts.fuchsiaDir = abs
		}
	}
	return opts
}

func printUsage(w io.Writer, programName string) {
	specs := commandSpecs()
	names := make([]string, 0, len(specs))
	for _, s := range specs {
		names = append(names, s.name)
	}
	fmt.Fprintf(w, "Usage: %s <command> [args...]\n", programName)
	fmt.Fprintf(w, "Commands: %s\n", strings.Join(names, ", "))
	for _, s := range specs {
		fmt.Fprintf(w, "  %s\n", s.usage)
	}
}

// execute parses args and runs the matching subcommand, returning a process exit code.
func execute(args []string, opts options) int {
	opts = normalizeOptions(opts)

	if len(args) == 0 {
		printUsage(opts.stderr, opts.programName)
		return exitUsage
	}

	command := args[0]
	if command == "-h" || command == "--help" {
		printUsage(opts.stdout, opts.programName)
		return exitOK
	}

	for _, d := range commands() {
		if d.name != command {
			continue
		}
		err := d.run(args[1:], opts)
		if err == nil {
			return exitOK
		}
		if errors.Is(err, flag.ErrHelp) {
			return exitOK
		}
		var uErr *usageError
		if errors.As(err, &uErr) {
			if uErr.Error() != "" {
				fmt.Fprintln(opts.stderr, uErr.Error())
			}
			return exitUsage
		}
		if err != silentError && err.Error() != "" {
			fmt.Fprintln(opts.stderr, err)
		}
		return exitError
	}

	fmt.Fprintf(opts.stderr, "Unknown command: %s\n", command)
	printUsage(opts.stderr, opts.programName)
	return exitUsage
}

func parseFlags(fs *flag.FlagSet, args []string) error {
	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return flag.ErrHelp
		}
		// flag.FlagSet already wrote the parse error to its configured output.
		return &usageError{}
	}
	return nil
}

func resolveReadmePath(path, fuchsiaDir string) string {
	if strings.HasPrefix(path, "//") {
		if fuchsiaDir == "" {
			fuchsiaDir = os.Getenv("FUCHSIA_DIR")
		}
		if fuchsiaDir != "" {
			if abs, err := filepath.Abs(fuchsiaDir); err == nil {
				fuchsiaDir = abs
			}
			return filepath.Join(fuchsiaDir, strings.TrimPrefix(path, "//"))
		}
		return strings.TrimPrefix(path, "//")
	}
	return path
}
