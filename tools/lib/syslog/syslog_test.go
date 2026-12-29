// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style
// license that can be found in the LICENSE file.

package syslog

import (
	"context"
	"errors"
	"io"
	"os"
	"runtime/pprof"
	"slices"
	"sync"
	"testing"
	"time"

	"go.fuchsia.dev/fuchsia/tools/lib/logger"
)

const testTimeout = time.Second

type fakeFFXClient struct {
	mockLogErrs   chan error
	mockLogStdout chan string
	waitErr       error
	waited        chan struct{}

	mu          sync.Mutex
	logArgs     [][]string
	logListener chan struct{}
}

func (c *fakeFFXClient) Log(ctx context.Context, output *io.Writer, args ...string) error {
	c.mu.Lock()
	c.logArgs = append(c.logArgs, slices.Clone(args))
	if c.logListener != nil {
		close(c.logListener)
		c.logListener = nil
	}
	c.mu.Unlock()

	for {
		select {
		case mockStdout := <-c.mockLogStdout:
			(*output).Write([]byte(mockStdout))
		case err := <-c.mockLogErrs:
			return err
		case <-ctx.Done():
			return ctx.Err()
		}
	}
}

func (c *fakeFFXClient) TargetWait(_ context.Context, _ ...string) error {
	close(c.waited)
	return c.waitErr
}

func (c *fakeFFXClient) listenForLog() <-chan struct{} {
	c.mu.Lock()
	if c.logListener == nil {
		c.logListener = make(chan struct{})
	}
	c.mu.Unlock()
	return c.logListener
}

func (c *fakeFFXClient) lastLogArgs() []string {
	c.mu.Lock()
	defer c.mu.Unlock()
	if len(c.logArgs) == 0 {
		return nil
	}
	return c.logArgs[len(c.logArgs)-1]
}

func startStream(ctx, loggerCtx context.Context, waitErr error) (*fakeFFXClient, io.Reader, <-chan error) {
	client := &fakeFFXClient{
		mockLogErrs:   make(chan error),
		mockLogStdout: make(chan string),
		waitErr:       waitErr,
		waited:        make(chan struct{}),
	}
	running := client.listenForLog()

	syslogger := &Syslogger{
		ffx: client,
	}
	pipeReader, pipeWriter := io.Pipe()
	streamErrs := syslogger.Stream(ctx, loggerCtx, pipeWriter)
	<-running
	return client, pipeReader, streamErrs
}

func runWithTimeout(t *testing.T, f func() error, failureMessage string) error {
	t.Helper()
	errs := make(chan error, 1)
	go func() {
		errs <- f()
	}()

	select {
	case err := <-errs:
		return err
	case <-time.After(testTimeout):
		pprof.Lookup("goroutine").WriteTo(os.Stderr, 1)
		t.Fatal(failureMessage)
	}
	return nil
}

func waitForSignal(t *testing.T, ch <-chan struct{}, failureMessage string) {
	t.Helper()
	runWithTimeout(t, func() error {
		<-ch
		return nil
	}, failureMessage)
}

func TestStream(t *testing.T) {
	l := logger.NewLogger(logger.NoLogLevel, nil, nil, nil, "")
	ctx := logger.WithLogger(context.Background(), l)

	t.Run("nil ffx returns error immediately", func(t *testing.T) {
		syslogger := NewFFXSyslogger(nil)
		streamErrs := syslogger.Stream(ctx, ctx, io.Discard)
		err := runWithTimeout(t, func() error {
			return <-streamErrs
		}, "expected nil ffx syslogger to fail immediately")
		if err == nil {
			t.Fatal("expected error for nil ffx instance, got nil")
		}
		if syslogger.IsRunning() {
			t.Error("expected IsRunning() to be false after failure")
		}
	})

	t.Run("streams stdout until context canceled", func(t *testing.T) {
		syslogCtx, cancel := context.WithCancel(ctx)
		defer cancel()
		client, streamOutput, streamErrs := startStream(syslogCtx, ctx, nil)

		stdout := "ABCDE"
		client.mockLogStdout <- stdout
		buf := make([]byte, len(stdout))
		if _, err := io.ReadAtLeast(streamOutput, buf, len(stdout)); err != nil {
			t.Fatalf("failed to read streamed output: %v", err)
		}
		if string(buf) != stdout {
			t.Errorf("unexpected bytes. wanted: %q, got: %q", stdout, string(buf))
		}

		runningAgain := client.listenForLog()
		cancel()

		err := runWithTimeout(t, func() error {
			return <-streamErrs
		}, "expected context cancellation to stop streaming")
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("unexpected streaming error: %v", err)
		}

		select {
		case <-runningAgain:
			t.Errorf("expected client.Log() to only be called once")
		default:
		}
		select {
		case <-client.waited:
			t.Errorf("client unexpectedly waited for target")
		default:
		}
	})

	t.Run("stops streaming if TargetWait fails", func(t *testing.T) {
		syslogCtx, cancel := context.WithCancel(ctx)
		defer cancel()
		client, _, streamErrs := startStream(syslogCtx, ctx, errors.New("wait failed"))

		runningAgain := client.listenForLog()
		logErr := errors.New("disconnected")
		client.mockLogErrs <- logErr

		waitForSignal(t, client.waited, "expected syslogger to call TargetWait after error")
		err := runWithTimeout(t, func() error {
			return <-streamErrs
		}, "expected TargetWait failure to stop streaming")
		if !errors.Is(err, logErr) {
			t.Fatalf("unexpected streaming error: %v, expected: %v", err, logErr)
		}

		select {
		case <-runningAgain:
			t.Errorf("expected client.Log() not to be called again after TargetWait failure")
		default:
		}
	})

	t.Run("recovers from error via TargetWait and restarts from boot", func(t *testing.T) {
		syslogCtx, cancel := context.WithCancel(ctx)
		defer cancel()
		client, streamOutput, _ := startStream(syslogCtx, ctx, nil)
		go io.ReadAll(streamOutput)

		// First trigger a clean exit so --since now is added, then verify
		// reconnecting after an error clears it.
		runningAfterCleanExit := client.listenForLog()
		client.mockLogErrs <- nil
		waitForSignal(t, runningAfterCleanExit, "expected syslogger to rerun ffx log after clean exit")
		if got := client.lastLogArgs(); !slices.Equal(got, []string{"--no-color", "--symbolize", "off", "--since", "now"}) {
			t.Fatalf("unexpected args after clean exit: got %v", got)
		}

		runningAgain := client.listenForLog()
		client.mockLogErrs <- errors.New("connection lost")

		waitForSignal(t, client.waited, "expected syslogger to call TargetWait after error")
		waitForSignal(t, runningAgain, "expected syslogger to restart ffx log after TargetWait")

		gotArgs := client.lastLogArgs()
		wantArgs := []string{"--no-color", "--symbolize", "off"}
		if !slices.Equal(gotArgs, wantArgs) {
			t.Errorf("unexpected args after reconnect: got %v, want %v", gotArgs, wantArgs)
		}
	})

	t.Run("reruns with --since now if ffx log exits cleanly", func(t *testing.T) {
		syslogCtx, cancel := context.WithCancel(ctx)
		defer cancel()
		client, _, _ := startStream(syslogCtx, ctx, nil)

		runningAgain := client.listenForLog()
		client.mockLogErrs <- nil

		waitForSignal(t, runningAgain, "expected syslogger to rerun ffx log after clean exit")

		gotArgs := client.lastLogArgs()
		wantArgs := []string{"--no-color", "--symbolize", "off", "--since", "now"}
		if !slices.Equal(gotArgs, wantArgs) {
			t.Errorf("unexpected args after clean exit: got %v, want %v", gotArgs, wantArgs)
		}
		select {
		case <-client.waited:
			t.Errorf("client unexpectedly called TargetWait after clean exit")
		default:
		}
	})
}
