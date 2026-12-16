// Copyright 2026 The Fuchsia Authors. All rights reserved.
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

	"go.fuchsia.dev/fuchsia/tools/mobly_test_parser"
	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
	"go.fuchsia.dev/fuchsia/tools/testing/testrunner/constants"
)

func usage() {
	fmt.Printf(`mobly_test_parser [mobly test command]

Reads stdout from the mobly test command, and writes a JSON formatted summary to stdout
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
			if canceledBeforeStart {
				return runtests.TestResult{Cases: mobly_test_parser.Parse(stdout)}
			}
			return mobly_test_parser.ParseWithLifecycle(stdout, runErr)
		},
	)
}

func main() {
	if retCode, err := mainImpl(); err != nil {
		fmt.Fprintf(os.Stderr, "%s\n", err)
		os.Exit(retCode)
	}
}
