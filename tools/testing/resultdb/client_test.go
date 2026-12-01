// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package resultdb

import (
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sort"
	"sync/atomic"
	"testing"

	"github.com/google/go-cmp/cmp"
	resultpb "go.chromium.org/luci/resultdb/proto/v1"
)

var testDataDir = flag.String("test_data_dir", "testdata", "Path to testdata/; only used in GN build")

func TestGetLUCICtx(t *testing.T) {
	old := os.Getenv("LUCI_CONTEXT")
	defer os.Setenv("LUCI_CONTEXT", old)
	os.Setenv("LUCI_CONTEXT", filepath.Join(*testDataDir, "lucictx.json"))
	client, err := NewClient()
	if err != nil {
		t.Errorf("Cannot parse LUCI_CONTEXT: %v", err)
	}
	if client.resultSink.ResultSinkAddr != "result.sink" {
		t.Errorf("Incorrect value parsed for result_sink address. Got %s", client.resultSink.ResultSinkAddr)
	}
	if client.resultSink.AuthToken != "token" {
		t.Errorf("Incorrect value parsed for result_sink auth_token field. Got %s", client.resultSink.AuthToken)
	}
}

func TestParse2Summary(t *testing.T) {
	t.Parallel()
	for _, name := range []string{"summary.json", "summary2.json"} {
		summary, err := ParseSummaryTests(filepath.Join(*testDataDir, name))
		if err != nil {
			t.Fatal(err)
		}
		testResults, _, skipped := SummaryToResultSink(summary, []*resultpb.StringPair{}, name)
		for _, testResult := range testResults {
			if len(testResult.TestId) == 0 {
				t.Errorf("Empty testId is not allowed.")
			}
		}
		if len(skipped) != 0 {
			t.Errorf("Tests got skipped %v, expect no skip", skipped)
		}
	}
}

func TestFailWithLongTestName(t *testing.T) {
	summary, err := ParseSummaryTests(filepath.Join(*testDataDir, "summary_long_name.json"))
	if err != nil {
		t.Fatal(err)
	}
	_, _, testsSkipped := SummaryToResultSink(summary, []*resultpb.StringPair{}, "")

	skippedTestName := "fuchsia-pkg://fuchsia.com/netstack-integration-tests#meta/netstack-inspect-integration-test.cm/:fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_inspect_dhcp_netdevice::_multiple_invalid_port_and_single_invalid_trans_proto_vec_packetattributes_ip_proto_packet_formats_ip_ipv4proto_proto_packet_formats_ip_ipproto_udp_port_invalid_port_packetattributes_ip_proto_packet_formats_ip_ipv4proto_proto_packet_formats_ip_ipproto_udp_port_invalid_port_packetattributes_ip_proto_packet_formats_ip_ipv4proto_proto_packet_formats_ip_ipproto_tcp_port_dhcp_client_port_"

	if len(testsSkipped) != 1 {
		t.Errorf("Incorrect number of skipped tests got: %d want %d", len(testsSkipped), 1)
	}
	if testsSkipped[0] != skippedTestName {
		t.Errorf("Incorrect skipped test, got: %s want %s", testsSkipped[0], skippedTestName)
	}
}

func TestParseExoneratedSummary(t *testing.T) {
	// 1. Load and map the custom summary containing exonerations
	summary, err := ParseSummaryTests(filepath.Join(*testDataDir, "summary_exonerated.json"))
	if err != nil {
		t.Fatal(err)
	}

	// Assert total count of target items in summary returned by ParseSummaryTests
	if len(summary.Tests) != 5 {
		t.Fatalf("Unexpected parsed tests count inside summary: got %d, want 5", len(summary.Tests))
	}

	results, exonerations, skipped := SummaryToResultSink(summary, []*resultpb.StringPair{}, "summary_exonerated.json")

	// Expect exactly 5 results:
	// - 1 from prefix/exonerated_target_only (exonerated target is mapped as FAILED)
	// - 2 from prefix/failed_target_with_exonerated_case (1 exonerated case (FAILED) + 1 passed case (PASSED); target details omitted per b/527958757)
	// - 1 from prefix/passed_target (passed target itself)
	// - 1 from prefix/skipped_target (skipped target itself)
	// - 0 from prefix/unloaded_target_exceeding_limit_... (skipped upload target due to name length exceeds 512 limit)
	if len(results) != 5 {
		t.Fatalf("Unexpected number of mapped results: got %d, want 5", len(results))
	}
	// Expect exactly 2 exonerations:
	// - 1 target exoneration from prefix/exonerated_target_only
	// - 1 case exoneration from prefix/failed_target_with_exonerated_case/SuiteX:CaseExonerated
	if len(exonerations) != 2 {
		t.Fatalf("Unexpected number of mapped exonerations: got %d, want 2", len(exonerations))
	}

	// Expect exactly 1 skipped target run exceeding the 512-byte limit
	if len(skipped) != 1 {
		t.Fatalf("Got %d skipped tests, want 1", len(skipped))
	}
	expectedSkippedName := "prefix/unloaded_target_exceeding_limit_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia_fuchsia"
	if skipped[0] != expectedSkippedName {
		t.Errorf("Unexpected skipped target returned: got %q, want %q", skipped[0], expectedSkippedName)
	}

	// 2. Verify mapped payload details
	// results[0]: prefix/exonerated_target_only (FAILED)
	if results[0].TestId != "prefix/exonerated_target_only" || results[0].StatusV2 != resultpb.TestResult_FAILED {
		t.Errorf("Unexpected mapped result 0: %+v", results[0])
	}

	// results[1]: prefix/failed_target_with_exonerated_case/SuiteX:CaseExonerated (FAILED)
	if results[1].TestId != "prefix/failed_target_with_exonerated_case/SuiteX:CaseExonerated" || results[1].StatusV2 != resultpb.TestResult_FAILED {
		t.Errorf("Unexpected mapped result 1: %+v", results[1])
	}
	if results[1].FailureReason == nil || len(results[1].FailureReason.Errors) == 0 || results[1].FailureReason.Errors[0].Message != "Flaky run instance" {
		t.Errorf("Unexpected FailureReason for result 1: %+v", results[1].FailureReason)
	}

	// results[2]: prefix/failed_target_with_exonerated_case/SuiteX:CasePassed (PASSED)
	if results[2].TestId != "prefix/failed_target_with_exonerated_case/SuiteX:CasePassed" || results[2].StatusV2 != resultpb.TestResult_PASSED {
		t.Errorf("Unexpected mapped result 2: %+v", results[2])
	}

	// results[3]: prefix/passed_target (PASSED)
	if results[3].TestId != "prefix/passed_target" || results[3].StatusV2 != resultpb.TestResult_PASSED {
		t.Errorf("Unexpected mapped result 3: %+v", results[3])
	}

	// results[4]: prefix/skipped_target (SKIPPED)
	if results[4].TestId != "prefix/skipped_target" || results[4].StatusV2 != resultpb.TestResult_SKIPPED {
		t.Errorf("Unexpected mapped result 4: %+v", results[4])
	}
	if results[4].SkippedReason == nil || results[4].SkippedReason.ReasonMessage != "skipped because unaffected" {
		t.Errorf("Skipped target mapped incorrect skipped reason, got: %+v", results[4].SkippedReason)
	}

	// Expect the exonerations mapped to:
	// - Case exoneration: prefix/failed_target_with_exonerated_case/SuiteX:CaseExonerated
	// - Target exoneration: prefix/exonerated_target_only
	exoneratedIDs := []string{exonerations[0].TestId, exonerations[1].TestId}
	sort.Strings(exoneratedIDs)
	expectedIDs := []string{
		"prefix/exonerated_target_only",
		"prefix/failed_target_with_exonerated_case/SuiteX:CaseExonerated",
	}
	if diff := cmp.Diff(exoneratedIDs, expectedIDs); diff != "" {
		t.Errorf("Exoneration IDs differ (-got +want):\n%s", diff)
	}
}

func TestSendData(t *testing.T) {
	var receivedBody string
	var receivedAuthHeader string
	var receivedPath string

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		receivedAuthHeader = r.Header.Get("Authorization")
		receivedPath = r.URL.Path
		b, err := io.ReadAll(r.Body)
		if err != nil {
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		receivedBody = string(b)
		w.WriteHeader(http.StatusOK)
		w.Write([]byte("{}"))
	}))
	defer server.Close()

	client := &Client{
		resultSink: &resultSink{
			AuthToken:      "test-token",
			ResultSinkAddr: server.Listener.Addr().String(),
		},
		httpClient: &http.Client{},
		semaphore:  make(chan struct{}, 1),
	}
	client.semaphore <- struct{}{}

	payload := `{"testResults":[{"testId":"foo"}]}`
	if err := client.SendData([]byte(payload), "ReportTestResults"); err != nil {
		t.Fatalf("SendData failed: %v", err)
	}

	if receivedAuthHeader != "ResultSink test-token" {
		t.Errorf("got auth header %q, want %q", receivedAuthHeader, "ResultSink test-token")
	}
	if receivedPath != "/prpc/luci.resultsink.v1.Sink/ReportTestResults" {
		t.Errorf("got path %q, want %q", receivedPath, "/prpc/luci.resultsink.v1.Sink/ReportTestResults")
	}
	if receivedBody != payload {
		t.Errorf("got body %q, want %q", receivedBody, payload)
	}
}

func TestSendDataError(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusBadRequest)
	}))
	defer server.Close()

	client := &Client{
		resultSink: &resultSink{
			AuthToken:      "test-token",
			ResultSinkAddr: server.Listener.Addr().String(),
		},
		httpClient: &http.Client{},
		semaphore:  make(chan struct{}, 1),
	}
	client.semaphore <- struct{}{}

	if err := client.SendData([]byte(`{}`), "ReportTestResults"); err == nil {
		t.Errorf("expected error for HTTP 400, got nil")
	}
}

func TestClientKeepAlive(t *testing.T) {
	var newConns atomic.Int64
	srv := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.Copy(io.Discard, r.Body)
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(")]}'\n{}\n"))
	}))
	srv.Config.ConnState = func(_ net.Conn, state http.ConnState) {
		if state == http.StateNew {
			newConns.Add(1)
		}
	}
	srv.Start()
	defer srv.Close()

	lucictxFile := filepath.Join(t.TempDir(), "lucictx.json")
	if err := os.WriteFile(lucictxFile, []byte(fmt.Sprintf(`{
		"result_sink": {
			"address": "%s",
			"auth_token": "test-token"
		}
	}`, srv.Listener.Addr().String())), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("LUCI_CONTEXT", lucictxFile)

	client, err := NewClient()
	if err != nil {
		t.Fatalf("NewClient failed: %s", err)
	}
	for i := 0; i < 20; i++ {
		if err := client.SendData([]byte(`{}`), "ReportTestResults"); err != nil {
			t.Fatalf("SendData(%d) failed: %s", i, err)
		}
	}
	if got := newConns.Load(); got != 1 {
		t.Errorf("sequential SendData opened %d TCP connections, want 1 reused keep-alive connection", got)
	}
}
