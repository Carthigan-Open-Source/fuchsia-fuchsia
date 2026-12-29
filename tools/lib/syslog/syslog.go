// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package syslog

import (
	"context"
	"fmt"
	"io"
	"time"

	"go.fuchsia.dev/fuchsia/tools/lib/ffxutil"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
	"go.fuchsia.dev/fuchsia/tools/lib/syslog/constants"
)

const (
	// The program on fuchsia used to stream system logs through a shell, not to
	// be confused with the zircon host tool "loglistener" (no underscore) used
	// to stream zircon-level logs to host.
	LogListener = "/bin/log_listener"
)

// Syslogger streams system logs from a Fuchsia instance via ffx.
type Syslogger struct {
	ffx     ffxClient
	running bool
}

type ffxClient interface {
	Log(ctx context.Context, output *io.Writer, args ...string) error
	TargetWait(ctx context.Context, args ...string) error
}

func LogListenerWithArgs(args ...string) []string {
	return append([]string{LogListener, "--no-color"}, args...)
}

// NewFFXSyslogger creates a new Syslogger which will use the provided ffx instance
// to capture syslogs.
func NewFFXSyslogger(ffx *ffxutil.FFXInstance) *Syslogger {
	if ffx == nil {
		return &Syslogger{}
	}
	return &Syslogger{
		ffx: ffx,
	}
}

// IsRunning returns whether the syslog is still streaming. Once the goroutine
// started in Stream() completes, this should return false.
func (s *Syslogger) IsRunning() bool {
	return s.running
}

// Stream writes system logs to a given writer, starting from the very beginning
// of the system's uptime. It keeps running until the context is canceled or until
// waiting for the target to reconnect fails; otherwise, it returns errors to
// the returned channel to signify the syslog was interrupted and restarted.
func (s *Syslogger) Stream(ctx, loggerCtx context.Context, output io.Writer) <-chan error {
	errs := make(chan error, 1)
	sendErr := func(errs chan error, err error) {
		// Wait a bit for any listeners to clear the channel first.
		time.Sleep(500 * time.Millisecond)
		select {
		case <-errs:
			// Clear the channel if nobody is listening.
		default:
			// Break out if channel is empty.
		}
		errs <- err
	}

	ffxLogAdditionalArgs := []string{}
	s.running = true
	go func() {
		for {
			if s.ffx == nil {
				err := fmt.Errorf("syslogger requires an ffx instance to run")
				logger.Errorf(loggerCtx, "error streaming syslog: %s", err)
				s.running = false
				sendErr(errs, err)
				close(errs)
				return
			}
			args := append([]string{"--no-color", "--symbolize", "off"}, ffxLogAdditionalArgs...)
			err := s.ffx.Log(ctx, &output, args...)
			if ctx.Err() == nil {
				if err != nil {
					logger.Debugf(loggerCtx, "error streaming syslog: %s", err)
				} else {
					logger.Debugf(loggerCtx, "ffx log exited successfully, will rerun")
					// Don't stream from the beginning of the system's uptime, since
					// that would include logs that we've already streamed.
					ffxLogAdditionalArgs = []string{"--since", "now"}
					continue
				}
			}

			// Context cancellation is the only mechanism for stopping this method,
			// so it generally indicates that the caller is exiting normally.
			if ctx.Err() != nil {
				logger.Debugf(loggerCtx, "syslog streaming complete: %s", err)
				s.running = false
				sendErr(errs, err)
				close(errs)
				return
			}

			logger.Errorf(loggerCtx, "syslog: ffx log failed; will wait for target and continue streaming: %s", err)
			if reconnectErr := s.ffx.TargetWait(ctx, "-t", "90"); reconnectErr != nil {
				// The context probably got cancelled before we were able to
				// reconnect.
				if ctx.Err() != nil {
					logger.Errorf(loggerCtx, "syslog: %s: %s", constants.CtxReconnectError, ctx.Err())
				}
				s.running = false
				sendErr(errs, err)
				close(errs)
				return
			}

			// Start streaming from the beginning of the system's uptime again now that
			// we're rebooting.
			ffxLogAdditionalArgs = []string{}
			logger.Infof(loggerCtx, "syslog: target reconnected")
			io.WriteString(output, "\n\n<< SYSLOG STREAM INTERRUPTED; RECONNECTING NOW >>\n\n")
			sendErr(errs, err)
		}
	}()
	return errs
}
