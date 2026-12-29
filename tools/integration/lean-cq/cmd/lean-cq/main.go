// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"syscall"

	"github.com/google/subcommands"

	leancq "go.fuchsia.dev/fuchsia/tools/integration/lean-cq"
	"go.fuchsia.dev/fuchsia/tools/lib/color"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
)

var (
	colors   = color.ColorAuto
	logLevel = logger.DebugLevel
)

func init() {
	flag.Var(&colors, "color", "use color in output, can be never, auto, always")
	flag.Var(&logLevel, "log-level", "output verbosity, can be fatal, error, warning, info, debug or trace")
}

// SelectCommand runs lean-cq builder and test selection.
type SelectCommand struct{}

func (*SelectCommand) Name() string     { return "select" }
func (*SelectCommand) Synopsis() string { return "Select builders and tests for lean-cq." }
func (*SelectCommand) Usage() string {
	return "lean-cq select\n"
}
func (*SelectCommand) SetFlags(_ *flag.FlagSet) {}

func (*SelectCommand) Execute(ctx context.Context, _ *flag.FlagSet, _ ...any) subcommands.ExitStatus {
	res, err := leancq.Select(ctx)
	if err != nil {
		logger.Errorf(ctx, "%s", err)
		return subcommands.ExitFailure
	}
	out, err := json.MarshalIndent(res, "", "  ")
	if err != nil {
		logger.Errorf(ctx, "failed to marshal result: %s", err)
		return subcommands.ExitFailure
	}
	fmt.Println(string(out))
	return subcommands.ExitSuccess
}

func main() {
	subcommands.Register(subcommands.HelpCommand(), "")
	subcommands.Register(subcommands.CommandsCommand(), "")
	subcommands.Register(subcommands.FlagsCommand(), "")
	subcommands.Register(&SelectCommand{}, "")

	flag.Parse()

	l := logger.NewLogger(logLevel, color.NewColor(colors), os.Stderr, os.Stderr, "lean-cq ")
	l.SetFlags(logger.Ltime | logger.Lmicroseconds | logger.Lshortfile)
	ctx := logger.WithLogger(context.Background(), l)
	ctx, cancel := signal.NotifyContext(ctx, syscall.SIGTERM, syscall.SIGINT)
	defer cancel()
	os.Exit(int(subcommands.Execute(ctx)))
}
