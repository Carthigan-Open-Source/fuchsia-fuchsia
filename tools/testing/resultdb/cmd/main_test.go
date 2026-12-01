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
	"sort"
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
		_ = json.NewEncoder(w).Encode([]resultdb.UploadRequest{
			{
				Endpoint: "ReportTestResults",
				Data:     json.RawMessage(`{"testResults":[{"testId":"foo"}]}`),
			},
			{
				Endpoint: "ReportTestExonerations",
				Data:     json.RawMessage(`{"testExonerations":[{"testId":"foo"}]}`),
			},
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
	testName    string
	scheme      string
	payload     []resultdb.UploadRequest
}

type mockResultSink struct {
	mu        sync.Mutex
	endpoints []string
	bodies    map[string][][]byte
	readErr   error
}

func setupMockResultSink(t *testing.T) *mockResultSink {
	t.Helper()
	sink := &mockResultSink{
		bodies: make(map[string][][]byte),
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(r.Body)
		sink.mu.Lock()
		sink.endpoints = append(sink.endpoints, r.URL.Path)
		if err != nil {
			if sink.readErr == nil {
				sink.readErr = err
			}
		} else {
			sink.bodies[r.URL.Path] = append(sink.bodies[r.URL.Path], body)
		}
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

func (s *mockResultSink) receivedEndpoints(t *testing.T) []string {
	t.Helper()
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.readErr != nil {
		t.Fatalf("mock server error: %s", s.readErr)
	}
	return append([]string(nil), s.endpoints...)
}

func (s *mockResultSink) endpointBodies(t *testing.T, endpoint string) [][]byte {
	t.Helper()
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.readErr != nil {
		t.Fatalf("mock server error: %s", s.readErr)
	}
	return append([][]byte(nil), s.bodies[endpoint]...)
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
	streamFn func(ctx context.Context, targetRealm, testName, scheme string, payload []byte) error,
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

func TestRunParent(t *testing.T) {
	sink := setupMockResultSink(t)
	summaryFile := writeTempSummary(t, "summary.json", `{
		"tests": [
			{
				"name": "fuchsia-pkg://fuchsia.com/my-pkg#meta/rust-test.cm",
				"result": "PASS",
				"tags": [
					{"key": "cpu", "value": "x64"},
					{"key": "os", "value": "fuchsia"},
					{"key": "scope", "value": "hermetic"}
				],
				"cases": [
					{
						"suite_name": "SuiteA",
						"case_name": "CaseA",
						"status": "PASS",
						"format": "Rust"
					}
				]
			},
			{
				"name": "host_x64/gtest_test",
				"result": "PASS",
				"cases": [
					{
						"suite_name": "SuiteB",
						"case_name": "CaseB",
						"status": "PASS",
						"format": "GoogleTest"
					}
				]
			}
		]
	}`)

	var mu sync.Mutex
	var invocations []streamInvocation
	setupParentRun(t, []string{summaryFile}, []string{"builder:test-builder"}, func(ctx context.Context, targetRealm, testName, scheme string, payload []byte) error {
		var reqs []resultdb.UploadRequest
		if err := json.Unmarshal(payload, &reqs); err != nil {
			return err
		}
		mu.Lock()
		invocations = append(invocations, streamInvocation{
			targetRealm: targetRealm,
			testName:    testName,
			scheme:      scheme,
			payload:     reqs,
		})
		mu.Unlock()
		return nil
	})

	if err := runParent(); err != nil {
		t.Fatalf("runParent failed: %v", err)
	}

	if len(invocations) != 2 {
		t.Fatalf("got %d invocations, want 2", len(invocations))
	}
	if diff := cmp.Diff([]string{
		"/prpc/luci.resultsink.v1.Sink/ReportInvocationLevelArtifacts",
	}, sink.receivedEndpoints(t)); diff != "" {
		t.Errorf("endpoints diff (-want +got):\n%s", diff)
	}

	sort.Slice(invocations, func(i, j int) bool {
		return invocations[i].testName < invocations[j].testName
	})

	inv1 := invocations[0]
	if inv1.testName != "fuchsia-pkg://fuchsia.com/my-pkg#meta/rust-test.cm" {
		t.Errorf("inv1 testName = %q", inv1.testName)
	}
	if inv1.scheme != "rust" {
		t.Errorf("inv1 scheme = %q, want rust", inv1.scheme)
	}
	if inv1.targetRealm != "fuchsia:ci" {
		t.Errorf("inv1 targetRealm = %q, want fuchsia:ci", inv1.targetRealm)
	}
	if len(inv1.payload) != 1 || inv1.payload[0].Endpoint != "ReportTestResults" {
		t.Errorf("inv1 payload unexpected: %+v", inv1.payload)
	}

	inv2 := invocations[1]
	if inv2.testName != "host_x64/gtest_test" {
		t.Errorf("inv2 testName = %q", inv2.testName)
	}
	if inv2.scheme != "gtest" {
		t.Errorf("inv2 scheme = %q, want gtest", inv2.scheme)
	}
	if inv2.targetRealm != "fuchsia:ci" {
		t.Errorf("inv2 targetRealm = %q, want fuchsia:ci", inv2.targetRealm)
	}
	if len(inv2.payload) != 1 || inv2.payload[0].Endpoint != "ReportTestResults" {
		t.Errorf("inv2 payload unexpected: %+v", inv2.payload)
	}
}

func TestRunParentCancellation(t *testing.T) {
	setupMockResultSink(t)

	var testEntries []string
	for i := 0; i < maxConcurrentStreams+2; i++ {
		testEntries = append(testEntries, fmt.Sprintf(`{"name": "host_x64/test_%d", "result": "PASS"}`, i))
	}
	summaryFile := writeTempSummary(t, "summary.json", fmt.Sprintf(`{"tests": [%s]}`, strings.Join(testEntries, ",")))

	var mu sync.Mutex
	activeCount := 0
	canceledCount := 0
	allWorkersStarted := make(chan struct{})
	wantErr := fmt.Errorf("simulated rdb stream failure")

	setupParentRun(t, []string{summaryFile}, nil, func(ctx context.Context, targetRealm, testName, scheme string, payload []byte) error {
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

	err := runParent()
	if err == nil || !strings.Contains(err.Error(), wantErr.Error()) {
		t.Fatalf("runParent() error = %v, want %v", err, wantErr)
	}

	mu.Lock()
	defer mu.Unlock()
	if activeCount != maxConcurrentStreams {
		t.Errorf("activeCount = %d, want %d (queued workers should not execute after cancellation)", activeCount, maxConcurrentStreams)
	}
	if canceledCount != maxConcurrentStreams-1 {
		t.Errorf("canceledCount = %d, want %d", canceledCount, maxConcurrentStreams-1)
	}
}

func TestRunParentSummaryErrorCancellation(t *testing.T) {
	setupMockResultSink(t)

	var testEntries []string
	for i := 0; i < maxConcurrentStreams+1; i++ {
		testEntries = append(testEntries, fmt.Sprintf(`{"name": "host_x64/test_%d", "result": "PASS"}`, i))
	}
	validSummary := writeTempSummary(t, "valid_summary.json", fmt.Sprintf(`{"tests": [%s]}`, strings.Join(testEntries, ",")))
	badSummary := writeTempSummary(t, "bad_summary.json", `{not valid json`)

	var mu sync.Mutex
	startedCount := 0
	canceledCount := 0
	allInitialWorkersStarted := make(chan struct{})

	setupParentRun(t, []string{validSummary, badSummary}, nil, func(ctx context.Context, targetRealm, testName, scheme string, payload []byte) error {
		mu.Lock()
		startedCount++
		id := startedCount
		if startedCount == maxConcurrentStreams {
			close(allInitialWorkersStarted)
		}
		mu.Unlock()

		// Wait until all maxConcurrentStreams initial slots are active inside
		// runRdbStream, then let worker 1 finish so g.Go for entry maxConcurrentStreams+1
		// unblocks and runParent advances to badSummary while maxConcurrentStreams-1
		// workers remain in flight.
		if id == 1 {
			<-allInitialWorkersStarted
			return nil
		}
		<-ctx.Done()
		mu.Lock()
		canceledCount++
		mu.Unlock()
		return ctx.Err()
	})

	err := runParent()
	if err == nil || !strings.Contains(err.Error(), fmt.Sprintf("failed processing summary %s", badSummary)) {
		t.Fatalf("runParent() error = %v, want error wrapping %q", err, badSummary)
	}

	mu.Lock()
	defer mu.Unlock()
	if canceledCount < maxConcurrentStreams-1 {
		t.Errorf("canceledCount = %d, want >= %d", canceledCount, maxConcurrentStreams-1)
	}
}

func TestRunParentBulkSkippedResults(t *testing.T) {
	type jsonBulkResult struct {
		TestID           string          `json:"testId"`
		TestIDStructured json.RawMessage `json:"testIdStructured"`
		StatusV2         string          `json:"statusV2"`
		SkippedReason    struct {
			Kind          string `json:"kind"`
			ReasonMessage string `json:"reasonMessage"`
		} `json:"skippedReason"`
	}

	sink := setupMockResultSink(t)
	summaryFile := writeTempSummary(t, "summary.json", `{
		"tests": [
			{
				"name": "fuchsia-pkg://fuchsia.com/my-pkg#meta/exec-test.cm",
				"result": "PASS"
			},
			{
				"name": "fuchsia-pkg://fuchsia.com/my-pkg#meta/skipped_a.cm",
				"result": "SKIP"
			},
			{
				"name": "host_x64/skipped_b",
				"result": "SKIP"
			}
		]
	}`)

	var mu sync.Mutex
	var streamedTests []string
	setupParentRun(t, []string{summaryFile}, []string{"builder:test-builder"}, func(ctx context.Context, targetRealm, testName, scheme string, payload []byte) error {
		mu.Lock()
		streamedTests = append(streamedTests, testName)
		mu.Unlock()
		return nil
	})

	if err := runParent(); err != nil {
		t.Fatalf("runParent failed: %s", err)
	}

	mu.Lock()
	gotStreamed := append([]string(nil), streamedTests...)
	mu.Unlock()
	if diff := cmp.Diff(gotStreamed, []string{
		"fuchsia-pkg://fuchsia.com/my-pkg#meta/exec-test.cm",
	}); diff != "" {
		t.Errorf("streamedTests diff (-got +want):\n%s", diff)
	}

	if diff := cmp.Diff(sink.receivedEndpoints(t), []string{
		"/prpc/luci.resultsink.v1.Sink/ReportInvocationLevelArtifacts",
		"/prpc/luci.resultsink.v1.Sink/ReportTestResults",
	}); diff != "" {
		t.Errorf("receivedEndpoints diff (-got +want):\n%s", diff)
	}
	var gotBulk []jsonBulkResult
	for _, body := range sink.endpointBodies(t, "/prpc/luci.resultsink.v1.Sink/ReportTestResults") {
		var req struct {
			TestResults []jsonBulkResult `json:"testResults"`
		}
		if err := json.Unmarshal(body, &req); err != nil {
			t.Fatalf("failed to unmarshal ReportTestResults payload: %s", err)
		}
		gotBulk = append(gotBulk, req.TestResults...)
	}
	if len(gotBulk) != 2 {
		t.Fatalf("got %d bulk results, want 2", len(gotBulk))
	}
	wantIDs := []string{
		"fuchsia-pkg://fuchsia.com/my-pkg#meta/skipped_a.cm",
		"host_x64/skipped_b",
	}
	for i, tr := range gotBulk {
		if tr.TestID != wantIDs[i] {
			t.Errorf("bulk result %d TestID = %q, want %q", i, tr.TestID, wantIDs[i])
		}
		if len(tr.TestIDStructured) != 0 {
			t.Errorf("bulk result %d TestIDStructured = %s, want omitted/nil", i, string(tr.TestIDStructured))
		}
		if tr.StatusV2 != "SKIPPED" {
			t.Errorf("bulk result %d StatusV2 = %q, want SKIPPED", i, tr.StatusV2)
		}
		if tr.SkippedReason.ReasonMessage != "skipped because unaffected" {
			t.Errorf("bulk result %d ReasonMessage = %q, want %q", i, tr.SkippedReason.ReasonMessage, "skipped because unaffected")
		}
	}
}
