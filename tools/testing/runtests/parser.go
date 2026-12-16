// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package runtests

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"time"

	"go.fuchsia.dev/fuchsia/tools/lib/jsonutil"
	"go.fuchsia.dev/fuchsia/tools/lib/subprocess"
)

// parserCleanupGracePeriod stays well under testrunner's 10s
// subprocess.cleanupGracePeriod so a host test parser still has time to write
// TEST_OUTPUT_SUMMARY_PATH if a child traps SIGTERM.
const parserCleanupGracePeriod = 5 * time.Second

// RunTestParser executes a host test command, mirrors its stdout to stdout
// while capturing it for parse, and writes the returned TestResult to
// outputSummaryPath when non-empty.
//
// parse receives the captured stdout, the error returned from running the
// command (nil on exit 0), and whether ctx was already canceled before the
// child process started.
func RunTestParser(
	ctx context.Context,
	args []string,
	stdout io.Writer,
	outputSummaryPath string,
	parse func(stdout []byte, runErr error, canceledBeforeStart bool) TestResult,
) (int, error) {
	if len(args) == 0 {
		return 1, fmt.Errorf("no test command specified")
	}
	var testErr error
	var retCode int
	stdoutForParsing := new(bytes.Buffer)
	testStdout := io.MultiWriter(stdout, stdoutForParsing)
	r := &subprocess.Runner{
		Env:                os.Environ(),
		CleanupGracePeriod: parserCleanupGracePeriod,
	}
	fmt.Fprintf(stdout, "Running %s\n", args[0])
	cmd := r.Command(args, subprocess.RunOptions{Stdout: testStdout})
	runErr := r.RunCommand(ctx, cmd)
	canceledBeforeStart := cmd.Process == nil && ctx.Err() != nil && errors.Is(runErr, ctx.Err())
	if runErr != nil {
		var exitErr *exec.ExitError
		if errors.As(runErr, &exitErr) {
			retCode = exitErr.ExitCode()
		} else {
			retCode = 1
		}
		testErr = fmt.Errorf("Error running test: %w", runErr)
	}

	if outputSummaryPath != "" {
		result := parse(stdoutForParsing.Bytes(), runErr, canceledBeforeStart)
		if err := jsonutil.WriteToFile(outputSummaryPath, result); err != nil {
			return retCode, fmt.Errorf("Error writing output: %w", err)
		}
	}
	return retCode, testErr
}
