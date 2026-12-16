// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"syscall"

	"go.fuchsia.dev/fuchsia/tools/rust_test_parser"
	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
	"go.fuchsia.dev/fuchsia/tools/testing/testrunner/constants"
)

func usage() {
	fmt.Printf(`rust_test_parser [rust test command]

Reads stdout from the rust test command, and writes a JSON formatted summary to stdout
of any error messages parsed from the logs.
`)
}

func mainImpl() (int, error) {
	flag.Usage = usage

	// Parse any global flags (e.g. those for glog)
	flag.Parse()

	ctx, cancel := signal.NotifyContext(context.Background(), syscall.SIGTERM, syscall.SIGINT)
	defer cancel()

	return runtests.RunTestParser(
		ctx,
		flag.Args(),
		os.Stdout,
		os.Getenv(constants.TestOutputSummaryPathEnvKey),
		func(stdout []byte, runErr error, canceledBeforeStart bool) runtests.TestResult {
			result := runtests.TestResult{Cases: rust_test_parser.Parse(stdout)}
			if !canceledBeforeStart {
				result.SetLifecycleFromRunError(runErr, 101)
			}
			return result
		},
	)
}

func main() {
	if retCode, err := mainImpl(); err != nil {
		fmt.Fprintf(os.Stderr, "%s\n", err)
		os.Exit(retCode)
	}
}
