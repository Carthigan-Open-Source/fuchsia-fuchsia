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
	"strconv"
	"strings"

	"go.fuchsia.dev/fuchsia/tools/readme_fuchsia"
)

const (
	getUsage = "get [--block <index|name>] <field> [path/to/README.fuchsia]"
	setUsage = "set [--block <index|name>] <field> <value> [path/to/README.fuchsia]"
	addUsage = "add [--block <index|name>] <field> <value> [path/to/README.fuchsia]"
)

type blockFlags struct {
	fs    *flag.FlagSet
	block *string
}

func newBlockFlagSet(name string, stderr io.Writer) blockFlags {
	fs := flag.NewFlagSet(name, flag.ContinueOnError)
	fs.SetOutput(stderr)
	block := fs.String("block", "", "Target block by index (0-based) or project Name (default is first block)")
	return blockFlags{
		fs:    fs,
		block: block,
	}
}

func selectBlock(readmes *[]*readme_fuchsia.Readme, blockSpec string, allowCreate bool) (*readme_fuchsia.Readme, error) {
	if len(*readmes) == 0 {
		if allowCreate && (blockSpec == "" || blockSpec == "0") {
			newReadme := &readme_fuchsia.Readme{}
			*readmes = append(*readmes, newReadme)
			return newReadme, nil
		}
		if !allowCreate {
			return nil, errors.New("no projects found in README.fuchsia")
		}
	}

	if blockSpec == "" {
		return (*readmes)[0], nil
	}

	if idx, err := strconv.Atoi(blockSpec); err == nil {
		if idx < 0 || idx > len(*readmes) || (idx == len(*readmes) && !allowCreate) {
			return nil, fmt.Errorf("block index %d out of range (found %d blocks)", idx, len(*readmes))
		}
		if idx == len(*readmes) {
			newReadme := &readme_fuchsia.Readme{}
			*readmes = append(*readmes, newReadme)
			return newReadme, nil
		}
		return (*readmes)[idx], nil
	}

	for _, r := range *readmes {
		if strings.EqualFold(r.Name, blockSpec) {
			return r, nil
		}
	}

	if allowCreate {
		newReadme := &readme_fuchsia.Readme{Name: blockSpec}
		*readmes = append(*readmes, newReadme)
		return newReadme, nil
	}

	return nil, fmt.Errorf("no block found matching %q", blockSpec)
}

func runGet(args []string, opts options) error {
	bf := newBlockFlagSet("get", opts.stderr)
	if err := parseFlags(bf.fs, args); err != nil {
		return err
	}

	if bf.fs.NArg() < 1 || bf.fs.NArg() > 2 {
		return usageErrorf("usage: %s", getUsage)
	}

	field := bf.fs.Arg(0)
	readmePath := "README.fuchsia"
	if bf.fs.NArg() == 2 {
		readmePath = bf.fs.Arg(1)
	}
	readmePath = resolveReadmePath(readmePath, opts.fuchsiaDir)

	readmes, err := readme_fuchsia.ParseFile(readmePath)
	if err != nil {
		return fmt.Errorf("failed to parse %s: %w", readmePath, err)
	}

	readme, err := selectBlock(&readmes, *bf.block, false)
	if err != nil {
		return fmt.Errorf("failed to select block in %s: %w", readmePath, err)
	}
	val, ok := readme.GetField(field)
	if !ok {
		return fmt.Errorf("field %q not found in %s", field, readmePath)
	}

	fmt.Fprintln(opts.stdout, val)
	return nil
}

func runSet(args []string, opts options) error {
	return runMutateField("set", setUsage, args, opts, func(r *readme_fuchsia.Readme, field, value string) error {
		if err := r.SetField(field, value); err != nil {
			return fmt.Errorf("failed to set field %q: %w", field, err)
		}
		return nil
	})
}

func runAdd(args []string, opts options) error {
	return runMutateField("add", addUsage, args, opts, func(r *readme_fuchsia.Readme, field, value string) error {
		if err := r.AddField(field, value); err != nil {
			return fmt.Errorf("failed to add field %q: %w", field, err)
		}
		return nil
	})
}

func runMutateField(
	name string,
	usage string,
	args []string,
	opts options,
	mutate func(r *readme_fuchsia.Readme, field, value string) error,
) error {
	bf := newBlockFlagSet(name, opts.stderr)
	if err := parseFlags(bf.fs, args); err != nil {
		return err
	}

	if bf.fs.NArg() < 2 || bf.fs.NArg() > 3 {
		return usageErrorf("usage: %s", usage)
	}

	field := bf.fs.Arg(0)
	value := bf.fs.Arg(1)
	readmePath := "README.fuchsia"
	if bf.fs.NArg() == 3 {
		readmePath = bf.fs.Arg(2)
	}
	readmePath = resolveReadmePath(readmePath, opts.fuchsiaDir)

	readmes, err := readme_fuchsia.ParseFile(readmePath)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			readmes = []*readme_fuchsia.Readme{}
		} else {
			return fmt.Errorf("failed to parse %s: %w", readmePath, err)
		}
	}

	readme, err := selectBlock(&readmes, *bf.block, true)
	if err != nil {
		return fmt.Errorf("failed to select block in %s: %w", readmePath, err)
	}
	if err := mutate(readme, field, value); err != nil {
		return err
	}

	formatted := readme_fuchsia.Format(readmes)
	if err := os.MkdirAll(filepath.Dir(readmePath), 0755); err != nil {
		return fmt.Errorf("failed to create directory for %s: %w", readmePath, err)
	}
	if err := os.WriteFile(readmePath, []byte(formatted), 0644); err != nil {
		return fmt.Errorf("failed to write to %s: %w", readmePath, err)
	}

	return nil
}
