// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/google/go-cmp/cmp"
	resultpb "go.chromium.org/luci/resultdb/proto/v1"
	"google.golang.org/protobuf/testing/protocmp"

	"go.fuchsia.dev/fuchsia/tools/testing/resultdb"
)

func TestStringPairConvert(t *testing.T) {
	tests := []struct {
		tag  string
		want *resultpb.StringPair
	}{
		{
			tag:  "swarming_id   :   foo_bar",
			want: &resultpb.StringPair{Key: "swarming_id", Value: "foo_bar"},
		},
		{
			tag:  "swarming-bot-id: abc-def",
			want: &resultpb.StringPair{Key: "swarming-bot-id", Value: "abc-def"},
		},
	}
	for _, tc := range tests {
		got, err := stringPairFromString(tc.tag)
		if err != nil {
			t.Errorf("stringPairFromString(%s) errored %v", tc.tag, err)
		}
		if diff := cmp.Diff(tc.want, got, protocmp.Transform()); diff != "" {
			t.Errorf("stringPairFromString diff (-want +got):\n%s", diff)
		}
	}
}

func TestConvertTags(t *testing.T) {
	tags := []string{"tag1:value1", "  tag2  :  value2  ", "tag3:"}
	out, err := convertTags(tags)
	if err != nil {
		t.Errorf("convertTags(%v) errored %v", tags, err)
	}
	if len(out) != len(tags) {
		t.Errorf("convertTags(%v) did not convert to the correct number of keypairs %v", tags, len(tags))
	}
	for _, pair := range out {
		if strings.Contains(pair.Key, " ") || strings.Contains(pair.Value, " ") {
			t.Errorf("convertTags(%v) = %v did not did not remove extra space", tags, pair)
		}
	}
}

func TestReadRealmFromLUCIContext(t *testing.T) {
	t.Run("valid realm", func(t *testing.T) {
		lucictxFile := filepath.Join(t.TempDir(), "lucictx.json")
		if err := os.WriteFile(lucictxFile, []byte(`{"realm": {"name": "fuchsia:ci"}}`), 0600); err != nil {
			t.Fatal(err)
		}
		oldCtx := os.Getenv("LUCI_CONTEXT")
		defer os.Setenv("LUCI_CONTEXT", oldCtx)
		os.Setenv("LUCI_CONTEXT", lucictxFile)

		realm, err := readRealmFromLUCIContext()
		if err != nil {
			t.Fatalf("readRealmFromLUCIContext failed: %v", err)
		}
		if realm != "fuchsia:ci" {
			t.Errorf("readRealmFromLUCIContext got %q, want fuchsia:ci", realm)
		}
	})

	t.Run("missing realm name", func(t *testing.T) {
		lucictxFile := filepath.Join(t.TempDir(), "lucictx.json")
		if err := os.WriteFile(lucictxFile, []byte(`{"realm": {}}`), 0600); err != nil {
			t.Fatal(err)
		}
		oldCtx := os.Getenv("LUCI_CONTEXT")
		defer os.Setenv("LUCI_CONTEXT", oldCtx)
		os.Setenv("LUCI_CONTEXT", lucictxFile)

		if _, err := readRealmFromLUCIContext(); err == nil {
			t.Errorf("readRealmFromLUCIContext expected error for missing realm name, got nil")
		}
	})
}

func TestRunPost(t *testing.T) {
	var receivedEndpoints []string
	var receivedAuthHeader string

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		receivedAuthHeader = r.Header.Get("Authorization")
		receivedEndpoints = append(receivedEndpoints, r.URL.Path)
		w.WriteHeader(http.StatusOK)
		w.Write([]byte("{}"))
	}))
	defer server.Close()

	lucictxFile := filepath.Join(t.TempDir(), "lucictx.json")
	if err := os.WriteFile(lucictxFile, []byte(fmt.Sprintf(`{
		"result_sink": {
			"address": "%s",
			"auth_token": "test-token"
		},
		"realm": {
			"name": "fuchsia:ci"
		}
	}`, server.Listener.Addr().String())), 0600); err != nil {
		t.Fatal(err)
	}

	oldCtx := os.Getenv("LUCI_CONTEXT")
	defer os.Setenv("LUCI_CONTEXT", oldCtx)
	os.Setenv("LUCI_CONTEXT", lucictxFile)

	oldStdin := os.Stdin
	defer func() { os.Stdin = oldStdin }()
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stdin = r
	go func() {
		defer w.Close()
		enc := json.NewEncoder(w)
		_ = enc.Encode(resultdb.UploadRequest{
			Endpoint: "ReportTestResults",
			Data:     json.RawMessage(`{"testResults":[{"testId":"foo"}]}`),
		})
		_ = enc.Encode(resultdb.UploadRequest{
			Endpoint: "ReportTestExonerations",
			Data:     json.RawMessage(`{"testExonerations":[{"testId":"foo"}]}`),
		})
	}()

	if err := runPost(); err != nil {
		t.Fatalf("runPost failed: %v", err)
	}

	if receivedAuthHeader != "ResultSink test-token" {
		t.Errorf("got auth header %q, want %q", receivedAuthHeader, "ResultSink test-token")
	}
	if diff := cmp.Diff([]string{
		"/prpc/luci.resultsink.v1.Sink/ReportTestResults",
		"/prpc/luci.resultsink.v1.Sink/ReportTestExonerations",
	}, receivedEndpoints); diff != "" {
		t.Errorf("endpoints diff (-want +got):\n%s", diff)
	}
}

type streamInvocation struct {
	targetRealm string
	moduleName  string
	scheme      string
	requests    []resultdb.UploadRequest
}

type mockResultSink struct {
	mu          sync.Mutex
	endpoints   []string
	authHeaders []string
}

func setupMockResultSink(t *testing.T) *mockResultSink {
	t.Helper()
	sink := &mockResultSink{}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.Copy(io.Discard, r.Body)
		sink.mu.Lock()
		sink.endpoints = append(sink.endpoints, r.URL.Path)
		sink.authHeaders = append(sink.authHeaders, r.Header.Get("Authorization"))
		sink.mu.Unlock()
		w.WriteHeader(http.StatusOK)
		w.Write([]byte("{}"))
	}))
	t.Cleanup(server.Close)

	lucictxFile := filepath.Join(t.TempDir(), "lucictx.json")
	if err := os.WriteFile(lucictxFile, []byte(fmt.Sprintf(`{
		"result_sink": {
			"address": "%s",
			"auth_token": "test-token"
		},
		"realm": {
			"name": "fuchsia:ci"
		}
	}`, server.Listener.Addr().String())), 0600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("LUCI_CONTEXT", lucictxFile)
	return sink
}

func (s *mockResultSink) receivedEndpoints() []string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]string(nil), s.endpoints...)
}

func (s *mockResultSink) receivedAuthHeaders() []string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]string(nil), s.authHeaders...)
}

func writeTempSummary(t *testing.T, name, content string) string {
	t.Helper()
	summaryFile := filepath.Join(t.TempDir(), name)
	if err := os.WriteFile(summaryFile, []byte(content), 0600); err != nil {
		t.Fatal(err)
	}
	return summaryFile
}

func setupParentRun(
	t *testing.T,
	summaryFiles []string,
	flagTags []string,
	streamFn func(ctx context.Context, targetRealm, moduleName, scheme string, stdin io.Reader) error,
) {
	t.Helper()
	oldRunRdbStream := runRdbStream
	oldSummaries, oldTags, oldOutputRoot, oldArtifacts := summaries, tags, outputRoot, invocationArtifacts
	t.Cleanup(func() {
		runRdbStream = oldRunRdbStream
		summaries, tags, outputRoot, invocationArtifacts = oldSummaries, oldTags, oldOutputRoot, oldArtifacts
	})
	runRdbStream = streamFn
	summaries = summaryFiles
	tags = flagTags
	outputRoot = t.TempDir()
	invocationArtifacts = nil
}

func decodeAllRequests(stdin io.Reader) ([]resultdb.UploadRequest, error) {
	var requests []resultdb.UploadRequest
	dec := json.NewDecoder(stdin)
	for {
		var req resultdb.UploadRequest
		if err := dec.Decode(&req); err != nil {
			if err == io.EOF {
				return requests, nil
			}
			return nil, err
		}
		requests = append(requests, req)
	}
}

func runTestParentSubInvocations(t *testing.T, flagTags []string) error {
	t.Helper()
	client, err := resultdb.NewClient()
	if err != nil {
		return err
	}
	tagPairs, err := convertTags(flagTags)
	if err != nil {
		return err
	}
	parentArtifacts := resultdb.InvocationLevelArtifacts(outputRoot, invocationArtifacts)
	if err := client.ReportInvocationLevelArtifacts(parentArtifacts); err != nil {
		return err
	}
	return runParentSubInvocations(client, parentArtifacts, tagPairs)
}

func TestRunParent(t *testing.T) {
	sink := setupMockResultSink(t)
	summaryFile := writeTempSummary(t, "summary.json", `{
		"tests": [
			{
				"name": "host_x64/test1",
				"result": "PASS"
			}
		]
	}`)

	setupParentRun(t, []string{summaryFile}, []string{"builder:test-builder"}, func(context.Context, string, string, string, io.Reader) error {
		t.Error("unexpected runRdbStream call in legacy runParent")
		return nil
	})

	if err := runParent(); err != nil {
		t.Fatalf("runParent failed: %v", err)
	}
	if diff := cmp.Diff([]string{
		"/prpc/luci.resultsink.v1.Sink/ReportInvocationLevelArtifacts",
		"/prpc/luci.resultsink.v1.Sink/ReportTestResults",
	}, sink.receivedEndpoints()); diff != "" {
		t.Errorf("endpoints diff (-want +got):\n%s", diff)
	}
	if diff := cmp.Diff([]string{
		"ResultSink test-token",
		"ResultSink test-token",
	}, sink.receivedAuthHeaders()); diff != "" {
		t.Errorf("auth headers diff (-want +got):\n%s", diff)
	}
}

func TestRunParentSubInvocations(t *testing.T) {
	sink := setupMockResultSink(t)
	tmpRoot := t.TempDir()
	t.Setenv("TMPDIR", tmpRoot)

	summaryFile := writeTempSummary(t, "summary.json", `{
		"tests": [
			{"name": "host_x64/script_a", "result": "PASS"},
			{
				"name": "fuchsia-pkg://fuchsia.com/pkg-r#meta/r1.cm",
				"result": "PASS",
				"cases": [{"suite_name": "ModA", "case_name": "test_1", "status": "PASS", "format": "Rust"}]
			},
			{"name": "fuchsia-pkg://fuchsia.com/skipped#meta/sk.cm", "result": "SKIP"}
		]
	}`)

	var mu sync.Mutex
	invByModule := make(map[string]streamInvocation)
	setupParentRun(t, []string{summaryFile}, nil, func(ctx context.Context, targetRealm, moduleName, scheme string, stdin io.Reader) error {
		if _, ok := stdin.(*os.File); !ok {
			t.Errorf("runRdbStream(%q) stdin = %T, want *os.File", moduleName, stdin)
		}
		requests, err := decodeAllRequests(stdin)
		if err != nil {
			return err
		}
		mu.Lock()
		defer mu.Unlock()
		if _, exists := invByModule[moduleName]; exists {
			t.Errorf("duplicate runRdbStream call for module %q", moduleName)
		}
		invByModule[moduleName] = streamInvocation{
			targetRealm: targetRealm,
			moduleName:  moduleName,
			scheme:      scheme,
			requests:    requests,
		}
		return nil
	})

	if err := runTestParentSubInvocations(t, []string{"builder:test-builder"}); err != nil {
		t.Fatalf("runParentSubInvocations failed: %v", err)
	}
	if entries, err := os.ReadDir(tmpRoot); err != nil {
		t.Fatal(err)
	} else if len(entries) != 0 {
		t.Errorf("expected temp partitioning dir to be removed after runParentSubInvocations, remaining: %v", entries)
	}
	if diff := cmp.Diff([]string{
		"/prpc/luci.resultsink.v1.Sink/ReportInvocationLevelArtifacts",
		"/prpc/luci.resultsink.v1.Sink/ReportTestResults",
	}, sink.receivedEndpoints()); diff != "" {
		t.Errorf("endpoints diff (-want +got):\n%s", diff)
	}

	if len(invByModule) != 2 {
		t.Fatalf("got %d sub-invocations, want 2: %+v", len(invByModule), invByModule)
	}
	for _, tc := range []struct {
		moduleName string
		scheme     string
	}{
		{moduleName: "host_x64/flat", scheme: "flat"},
		{moduleName: "fuchsia-pkg/Rust", scheme: "fuchsia"},
	} {
		inv := invByModule[tc.moduleName]
		if inv.targetRealm != "fuchsia:ci" || inv.scheme != tc.scheme || len(inv.requests) == 0 || inv.requests[0].Endpoint != "ReportTestResults" {
			t.Errorf("%s invocation = %+v, want realm=fuchsia:ci scheme=%q starting with ReportTestResults", tc.moduleName, inv, tc.scheme)
		}
	}
}

func TestRunParentSubInvocations_Cancellation(t *testing.T) {
	setupMockResultSink(t)
	tmpRoot := t.TempDir()
	t.Setenv("TMPDIR", tmpRoot)

	var testEntries []string
	for i := 0; i < maxConcurrentStreams+2; i++ {
		testEntries = append(testEntries, fmt.Sprintf(`{"name": "host_%d/test_%d", "result": "PASS", "cases": [{"suite_name": "S", "case_name": "C", "status": "PASS", "format": "Go"}]}`, i, i))
	}
	summaryFile := writeTempSummary(t, "summary.json", fmt.Sprintf(`{"tests": [%s]}`, strings.Join(testEntries, ",")))

	var mu sync.Mutex
	activeCount := 0
	canceledCount := 0
	allWorkersStarted := make(chan struct{})
	wantErr := fmt.Errorf("simulated rdb stream failure")

	setupParentRun(t, []string{summaryFile}, nil, func(ctx context.Context, targetRealm, moduleName, scheme string, stdin io.Reader) error {
		mu.Lock()
		activeCount++
		id := activeCount
		if activeCount == maxConcurrentStreams {
			close(allWorkersStarted)
		}
		mu.Unlock()

		<-allWorkersStarted
		if id == 1 {
			return wantErr
		}
		<-ctx.Done()
		mu.Lock()
		canceledCount++
		mu.Unlock()
		return ctx.Err()
	})

	err := runTestParentSubInvocations(t, nil)
	if err == nil || !strings.Contains(err.Error(), wantErr.Error()) {
		t.Fatalf("runParentSubInvocations() error = %v, want %v", err, wantErr)
	}

	mu.Lock()
	defer mu.Unlock()
	if activeCount != maxConcurrentStreams {
		t.Errorf("activeCount = %d, want %d (queued workers should not execute after cancellation)", activeCount, maxConcurrentStreams)
	}
	if canceledCount != maxConcurrentStreams-1 {
		t.Errorf("canceledCount = %d, want %d", canceledCount, maxConcurrentStreams-1)
	}
	if entries, err := os.ReadDir(tmpRoot); err != nil {
		t.Fatal(err)
	} else if len(entries) != 0 {
		t.Errorf("expected temp partitioning dir to be removed on cancellation/failure, remaining: %v", entries)
	}
}

func TestRunParentSubInvocations_OversizedTestID(t *testing.T) {
	setupMockResultSink(t)
	tmpRoot := t.TempDir()
	t.Setenv("TMPDIR", tmpRoot)

	longName := strings.Repeat("a", resultdb.MaxTestIDLength+1)
	summaryFile := writeTempSummary(t, "summary.json", fmt.Sprintf(`{
		"tests": [
			{"name": "host_x64/ok", "result": "PASS"},
			{"name": %q, "result": "FAIL"}
		]
	}`, longName))

	var streamedModules []string
	setupParentRun(t, []string{summaryFile}, nil, func(ctx context.Context, targetRealm, moduleName, scheme string, stdin io.Reader) error {
		streamedModules = append(streamedModules, moduleName)
		_, err := io.ReadAll(stdin)
		return err
	})

	err := runTestParentSubInvocations(t, nil)
	want := fmt.Sprintf("exceeding byte limit %d", resultdb.MaxTestIDLength)
	if err == nil || !strings.Contains(err.Error(), want) {
		t.Fatalf("runParentSubInvocations() error = %v, want substring %q", err, want)
	}
	if diff := cmp.Diff([]string{"host_x64/flat"}, streamedModules); diff != "" {
		t.Errorf("streamedModules diff (-want +got):\n%s", diff)
	}
	if entries, err := os.ReadDir(tmpRoot); err != nil {
		t.Fatal(err)
	} else if len(entries) != 0 {
		t.Errorf("expected temp partitioning files to be removed, remaining: %v", entries)
	}
}
