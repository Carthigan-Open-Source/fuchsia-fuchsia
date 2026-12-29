// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"bytes"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"strings"
	"sync"
	"time"

	"golang.org/x/sync/errgroup"

	resultpb "go.chromium.org/luci/resultdb/proto/v1"
	sinkpb "go.chromium.org/luci/resultdb/sink/proto/v1"

	"go.fuchsia.dev/fuchsia/tools/lib/flagmisc"
	"go.fuchsia.dev/fuchsia/tools/testing/resultdb"
)

// Cap per-process concurrency at 25: each active stream spawns `rdb` +
// `resultdb -post` (~30-50 MB RSS combined), and recipes run multiple
// shards' `upload to resultdb` steps in parallel on the same builder VM.
const maxConcurrentStreams = 25

var (
	summaries           flagmisc.StringsValue
	tags                flagmisc.StringsValue
	outputRoot          string
	invocationArtifacts flagmisc.StringsValue
	isPost              bool
	outputMu            sync.Mutex

	// runRdbStream executes an rdb stream sub-invocation reading JSON upload
	// request batches from stdin.
	// Exposed as a variable so unit tests can mock sub-invocation dispatch
	// without spawning external processes.
	runRdbStream = func(ctx context.Context, targetRealm, moduleName, scheme string, stdin io.Reader) error {
		selfExe, err := os.Executable()
		if err != nil {
			return fmt.Errorf("failed to get self executable path: %w", err)
		}
		cmd := exec.CommandContext(ctx, "rdb",
			"stream",
			"-new",
			"-include",
			"-inherit-sources",
			"-realm="+targetRealm,
			"-module-name="+moduleName,
			"-module-scheme="+scheme,
			"-previous-test-id-prefix=",
			"--",
			selfExe,
			"-post",
		)
		// Send SIGINT on cancellation so `rdb stream` runs its deferred
		// finalization instead of leaving the sub-invocation ACTIVE. If the
		// process does not exit within WaitDelay, os/exec sends SIGKILL.
		cmd.Cancel = func() error {
			return cmd.Process.Signal(os.Interrupt)
		}
		cmd.WaitDelay = 10 * time.Second
		cmd.Stdin = stdin
		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		err = cmd.Run()
		if stdout.Len() > 0 || stderr.Len() > 0 {
			outputMu.Lock()
			if stdout.Len() > 0 {
				fmt.Fprintf(os.Stdout, "[%s]\n%s\n", moduleName, stdout.Bytes())
			}
			if stderr.Len() > 0 {
				fmt.Fprintf(os.Stderr, "[%s]\n%s\n", moduleName, stderr.Bytes())
			}
			outputMu.Unlock()
		}
		if err != nil {
			return fmt.Errorf("rdb stream failed for module %s (scheme %s): %w", moduleName, scheme, err)
		}
		return nil
	}
)

func main() {
	if err := mainImpl(); err != nil {
		fmt.Fprintf(os.Stderr, "ResultDB upload errored: %v\n", err)
		os.Exit(1)
	}
}

func mainImpl() error {
	flag.Var(&summaries, "summary", "Repeated flag, file location to summary.json."+
		" To pass in multiple files do '--summary file1.json --summary file2.json'")
	flag.Var(&tags, "tag", "Repeated flag, add tag to all test case and test suites."+
		" Uses the format key:value. To pass in multiple tags do '--tag key1:val1 --tag key2:val2'")
	flag.StringVar(&outputRoot, "output", "",
		"Output root path to be joined with 'output_file' field in summary.json. If not set, current directory will be used.")
	flag.Var(&invocationArtifacts, "invocation-artifact", "Repeated flag, path of file to upload as an invocation-level artifact.")
	flag.BoolVar(&isPost, "post", false, "Post test results read from stdin directly to ResultSink inside rdb stream.")

	flag.Parse()

	if isPost {
		return runPost()
	}
	return runParent()
}

func postNDJSON(ctx context.Context, client *resultdb.Client, r io.Reader) error {
	dec := json.NewDecoder(r)
	for {
		if err := ctx.Err(); err != nil {
			return err
		}
		var req resultdb.UploadRequest
		if err := dec.Decode(&req); err != nil {
			if err == io.EOF {
				break
			}
			return fmt.Errorf("failed to decode upload request: %w", err)
		}
		if err := client.SendData(ctx, req.Data, req.Endpoint); err != nil {
			return err
		}
	}
	return nil
}

func runPost() error {
	client, err := resultdb.NewClient()
	if err != nil {
		return err
	}
	return postNDJSON(context.Background(), client, os.Stdin)
}

type luciRealmContext struct {
	Realm struct {
		Name string `json:"name"`
	} `json:"realm"`
}

// readRealmFromLUCIContext extracts the realm name from $LUCI_CONTEXT.
// This is extracted into a standalone function primarily to enable unit testing.
func readRealmFromLUCIContext() (string, error) {
	ctxPath := os.Getenv("LUCI_CONTEXT")
	if ctxPath == "" {
		return "", fmt.Errorf("LUCI_CONTEXT environment variable is not set")
	}
	b, err := os.ReadFile(ctxPath)
	if err != nil {
		return "", err
	}
	var ctx luciRealmContext
	if err = json.Unmarshal(b, &ctx); err != nil {
		return "", err
	}
	if ctx.Realm.Name == "" {
		return "", fmt.Errorf("realm.name is missing or empty in LUCI_CONTEXT (%s)", ctxPath)
	}
	return ctx.Realm.Name, nil
}

func runParent() error {
	tagPairs, err := convertTags(tags)
	if err != nil {
		return err
	}

	client, err := resultdb.NewClient()
	if err != nil {
		return err
	}

	parentArtifacts := resultdb.InvocationLevelArtifacts(outputRoot, invocationArtifacts)

	// Enqueue invocation-level artifacts (such as 100+ MB Swarming and device
	// logs) before streaming summaries so ResultSink uploads them in the
	// background while test results are converted.
	if err := client.ReportInvocationLevelArtifacts(parentArtifacts); err != nil {
		return err
	}

	allTestsSkipped, err := client.ReportSummaries(summaries, tagPairs, outputRoot)
	if err != nil {
		return err
	}

	if len(allTestsSkipped) > 0 {
		return fmt.Errorf("Some tests could not be uploaded due to testname exceeding byte limit %d.", resultdb.MaxTestIDLength)
	}
	return nil
}

func runParentSubInvocations(client *resultdb.Client, parentArtifacts map[string]*sinkpb.Artifact, tagPairs []*resultpb.StringPair) error {
	targetRealm, err := readRealmFromLUCIContext()
	if err != nil {
		return err
	}

	// Phase 1: partition summary.json streams into one temp NDJSON file per unique
	// SubInvocationTarget (plus a parent batch file for caseless skipped tests).
	batches, hasOversizedTestIds, err := resultdb.PartitionSummarySubInvocations(summaries, tagPairs, outputRoot, parentArtifacts)
	if err != nil {
		return err
	}
	// Fallback cleanup for batch files whose upload goroutine never ran (e.g.
	// if Phase 2 aborts early on errgroup cancellation).
	defer func() {
		for _, b := range batches {
			_ = os.Remove(b.FilePath)
		}
	}()

	// Phase 2: upload each partitioned file to its sub-invocation or parent ResultSink.
	if err := uploadSubInvocations(client, targetRealm, batches); err != nil {
		return err
	}

	if hasOversizedTestIds {
		return fmt.Errorf("Some tests could not be uploaded due to testname exceeding byte limit %d.", resultdb.MaxTestIDLength)
	}
	return nil
}

func uploadSubInvocations(client *resultdb.Client, targetRealm string, batches []resultdb.SubInvocationBatch) error {
	g, ctx := errgroup.WithContext(context.Background())
	g.SetLimit(maxConcurrentStreams)

	for _, batch := range batches {
		g.Go(func() (retErr error) {
			if err := ctx.Err(); err != nil {
				return err
			}
			// Reclaim temp disk space eagerly as each batch finishes rather than
			// waiting for all Phase 2 uploads to complete.
			defer func() {
				_ = os.Remove(batch.FilePath)
			}()
			f, err := os.Open(batch.FilePath)
			if err != nil {
				return err
			}
			defer func() {
				if err := f.Close(); err != nil && retErr == nil {
					retErr = fmt.Errorf("failed to close batch file %s: %w", batch.FilePath, err)
				}
			}()
			if batch.Target.ModuleName == "" {
				return postNDJSON(ctx, client, f)
			}
			return runRdbStream(ctx, targetRealm, batch.Target.ModuleName, batch.Target.ModuleScheme, f)
		})
	}
	return g.Wait()
}

func convertTags(tags []string) ([]*resultpb.StringPair, error) {
	t := []*resultpb.StringPair{}
	for _, tag := range tags {
		pair, err := stringPairFromString(tag)
		if err != nil {
			return nil, err
		}
		t = append(t, pair)
	}
	return t, nil
}

// stringPairFromString creates a pb.StringPair from the given key:val string.
func stringPairFromString(s string) (*resultpb.StringPair, error) {
	p := strings.SplitN(s, ":", 2)
	if len(p) != 2 {
		return nil, fmt.Errorf("cannot match tag content %s in the format key:value", s)
	}
	return &resultpb.StringPair{Key: strings.TrimSpace(p[0]), Value: strings.TrimSpace(p[1])}, nil
}
