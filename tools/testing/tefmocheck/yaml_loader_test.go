// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package tefmocheck

import (
	_ "embed"
	"regexp"
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
)

//go:embed check-configs.yaml
var embeddedCheckConfigsYAML []byte

func TestLoadChecksFromYAML(t *testing.T) {
	yamlData := `
failure_mode_checks:
  - kind: "string_in_log"
    string: "Exceeded safe temperature range"
    category: "system_or_test"
    log_types:
      - syslogType
  - kind: "string_in_log"
    string: "botanist ERROR: SerialReadErrorMsg"
    category: "system_or_test"
    log_types:
      - swarmingOutputType
  - kind: "string_in_log"
    string: "cas: failed to call UploadIfMissing"
    category: "infra"
    infra_domain: "tools"
    log_types:
      - swarmingOutputType
    only_on_states:
      - BOT_DIED
    skip_passed_test: true
    ignore_flakes: true
    attribute_to_test: true
    add_tag: true
    emit_top_level_test: true
  - kind: "string_in_log"
    string: "DEVICE SUSPEND TIMED OUT"
    category: "system_or_test"
    log_types:
      - serialLogType
      - syslogType
  - kind: "string_in_log"
    name: "regex_check"
    string: 'error \d+: .*\ndetail'
    category: "system_or_test"
    is_regex: true
    prefilter_prefix: "detail"
    log_types:
      - swarmingOutputType
    skip_passed_task: true
    attribute_to_test: true
    add_tag: true
  - kind: "string_in_log"
    string: "critical to root job killed with"
    category: "system_or_test"
    log_types:
      - swarmingOutputType
      - serialLogType
      - syslogType
    except_blocks:
        # LINT.IfChange(mobly_test_start)
      - start_string: "======== Mobly config content ========"
        # LINT.ThenChange(//src/testing/end_to_end/mobly_driver/mobly_driver/api/api_infra.py:mobly_test_start)
        # LINT.IfChange(mobly_test_end)
        end_string: "[=====MOBLY RESULTS=====]"
        # LINT.ThenChange(//src/testing/end_to_end/mobly_driver/mobly_driver/api/api_infra.py:mobly_test_end)
      - start_string: "=== RUN   TestKillCriticalProcess"
        end_string: "--- PASS: TestKillCriticalProcess"
      - start_string: "=== RUN   TestOOMHard"
        end_string: "--- PASS: TestOOMHard"
`

	checks, err := LoadChecksFromYAML([]byte(yamlData))
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %v", err)
	}

	exceptBlocks := []*logBlock{
		{
			startString: "======== Mobly config content ========",
			endString:   "[=====MOBLY RESULTS=====]",
		},
		{
			startString: "=== RUN   TestKillCriticalProcess",
			endString:   "--- PASS: TestKillCriticalProcess",
		},
		{
			startString: "=== RUN   TestOOMHard",
			endString:   "--- PASS: TestOOMHard",
		},
	}

	testRegex := regexp.MustCompile(`error \d+: .*\ndetail`)

	expected := []FailureModeCheck{
		&stringInLogCheck{
			String:          "Exceeded safe temperature range",
			FailureCategory: runtests.CategorySystemOrTest,
			Type:            syslogType,
		},
		&stringInLogCheck{
			String:          "botanist ERROR: SerialReadErrorMsg",
			FailureCategory: runtests.CategorySystemOrTest,
			Type:            swarmingOutputType,
		},
		&stringInLogCheck{
			String:           "cas: failed to call UploadIfMissing",
			Type:             swarmingOutputType,
			FailureCategory:  runtests.CategoryInfra,
			Domain:           runtests.InfraDomainTools,
			OnlyOnStates:     []string{"BOT_DIED"},
			SkipPassedTest:   true,
			IgnoreFlakes:     true,
			AttributeToTest:  true,
			AddTag:           true,
			emitTopLevelTest: true,
		},
		&stringInLogCheck{
			String:          "DEVICE SUSPEND TIMED OUT",
			FailureCategory: runtests.CategorySystemOrTest,
			Type:            serialLogType,
		},
		&stringInLogCheck{
			String:          "DEVICE SUSPEND TIMED OUT",
			FailureCategory: runtests.CategorySystemOrTest,
			Type:            syslogType,
		},
		&stringInLogCheck{
			CheckName:            "regex_check",
			String:               `error \d+: .*\ndetail`,
			PrefilterPrefix:      "detail",
			prefilterPrefixBytes: []byte("detail"),
			FailureCategory:      runtests.CategorySystemOrTest,
			Type:                 swarmingOutputType,
			SkipPassedTask:       true,
			AttributeToTest:      true,
			AddTag:               true,
			regex:                testRegex,
		},
		&stringInLogCheck{
			String:          "critical to root job killed with",
			FailureCategory: runtests.CategorySystemOrTest,
			Type:            swarmingOutputType,
			ExceptBlocks:    exceptBlocks,
		},
		&stringInLogCheck{
			String:          "critical to root job killed with",
			FailureCategory: runtests.CategorySystemOrTest,
			Type:            serialLogType,
			ExceptBlocks:    exceptBlocks,
		},
		&stringInLogCheck{
			String:          "critical to root job killed with",
			FailureCategory: runtests.CategorySystemOrTest,
			Type:            syslogType,
			ExceptBlocks:    exceptBlocks,
		},
	}

	regexComparer := cmp.Comparer(func(a, b *regexp.Regexp) bool {
		if a == nil || b == nil {
			return a == b
		}
		return a.String() == b.String()
	})

	if diff := cmp.Diff(expected, checks, cmp.AllowUnexported(stringInLogCheck{}, logBlock{}), regexComparer); diff != "" {
		t.Errorf("LoadChecksFromYAML() returned diff (-want +got):\n%s", diff)
	}
}

func TestLoadChecksFromYAML_Errors(t *testing.T) {
	tests := []struct {
		name    string
		yaml    string
		wantErr string
	}{
		{
			name:    "string_in_log missing string",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', category: 'system_or_test', log_types: ['serialLogType']}]",
			wantErr: "field is required",
		},
		{
			name:    "string_in_log missing type",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', string: 'error', category: 'system_or_test'}]",
			wantErr: "field is required",
		},
		{
			name:    "string_in_log regex missing name",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', string: 'foo.*', category: 'system_or_test', is_regex: true, log_types: ['swarmingOutputType']}]",
			wantErr: "'name' field is required",
		},
		{
			name:    "string_in_log prefilter_prefix without regex",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', string: 'foo', category: 'system_or_test', prefilter_prefix: 'bar', log_types: ['swarmingOutputType']}]",
			wantErr: "'prefilter_prefix' field can only be set when 'is_regex' is true",
		},
		{
			name:    "string_in_log prefilter_prefix not in regex",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', name: 'typo', string: 'foo.*', category: 'system_or_test', is_regex: true, prefilter_prefix: 'bar', log_types: ['swarmingOutputType']}]",
			wantErr: "must appear in regex pattern",
		},
		{
			name:    "string_in_log invalid regex",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', name: 'bad', string: '[unclosed', category: 'system_or_test', is_regex: true, log_types: ['swarmingOutputType']}]",
			wantErr: "error parsing regexp",
		},
		{
			name:    "unknown kind",
			yaml:    "failure_mode_checks: [{kind: 'invalid_kind'}]",
			wantErr: "unknown check kind",
		},
		{
			name:    "unknown log type",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', string: 'error', category: 'system_or_test', log_types: ['invalidLogType']}]",
			wantErr: "invalid log type",
		},
		{
			name:    "missing category",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', string: 'error', log_types: ['swarmingOutputType']}]",
			wantErr: "invalid 'category' \"\"",
		},
		{
			name:    "invalid category",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', string: 'error', category: 'bogus', log_types: ['swarmingOutputType']}]",
			wantErr: "invalid 'category' \"bogus\"",
		},
		{
			name:    "deprecated infra_failure",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', string: 'error', infra_failure: true, category: 'infra', log_types: ['swarmingOutputType']}]",
			wantErr: "'infra_failure' is deprecated and unsupported",
		},
		{
			name:    "deprecated infra_failure false",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', string: 'error', infra_failure: false, category: 'system_or_test', log_types: ['swarmingOutputType']}]",
			wantErr: "'infra_failure' is deprecated and unsupported",
		},
		{
			name:    "invalid infra_domain",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', string: 'error', category: 'infra', infra_domain: 'network', log_types: ['swarmingOutputType']}]",
			wantErr: "invalid 'infra_domain'",
		},
		{
			name:    "infra_domain requires infra category",
			yaml:    "failure_mode_checks: [{kind: 'string_in_log', string: 'error', category: 'system_or_test', infra_domain: 'tools', log_types: ['swarmingOutputType']}]",
			wantErr: "'infra_domain' requires category \"infra\"",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			_, err := LoadChecksFromYAML([]byte(tt.yaml))
			if err == nil {
				t.Fatal("expected error, got nil")
			}
			if !strings.Contains(err.Error(), tt.wantErr) {
				t.Errorf("error %q does not contain %q", err.Error(), tt.wantErr)
			}
		})
	}
}

func TestLoadChecksFromYAMLEmpty(t *testing.T) {
	yamlData := "failure_mode_checks:\n"
	checks, err := LoadChecksFromYAML([]byte(yamlData))
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed on empty config: %v", err)
	}

	if len(checks) != 0 {
		t.Errorf("Expected 0 checks, got %d", len(checks))
	}
}

func TestStringInLogCheck_NameOverride(t *testing.T) {
	yamlData := `
failure_mode_checks:
  - kind: "string_in_log"
    name: "custom_string_name"
    string: "some specific error message"
    category: "system_or_test"
    log_types:
      - syslogType
  - kind: "string_in_log"
    string: "default string message"
    category: "system_or_test"
    log_types:
      - syslogType
`
	checks, err := LoadChecksFromYAML([]byte(yamlData))
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %v", err)
	}
	if len(checks) != 2 {
		t.Fatalf("got %d checks, want 2", len(checks))
	}
	if got, want := checks[0].Name(), "string_in_log/syslog.txt/custom_string_name"; got != want {
		t.Errorf("checks[0].Name() = %q, want %q", got, want)
	}
	if got, want := checks[1].Name(), "string_in_log/syslog.txt/default_string_message"; got != want {
		t.Errorf("checks[1].Name() = %q, want %q", got, want)
	}
}

func TestStringInLogCheck_EmitTopLevelTest(t *testing.T) {
	yamlData := `
failure_mode_checks:
  - kind: "string_in_log"
    string: "default check error"
    category: "system_or_test"
    log_types:
      - syslogType
  - kind: "string_in_log"
    string: "top level check error"
    category: "system_or_test"
    log_types:
      - syslogType
    emit_top_level_test: true
`
	checks, err := LoadChecksFromYAML([]byte(yamlData))
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %v", err)
	}
	if len(checks) != 2 {
		t.Fatalf("got %d checks, want 2", len(checks))
	}
	if checks[0].EmitTopLevelTest() {
		t.Errorf("checks[0].EmitTopLevelTest() = true, want false by default")
	}
	if !checks[1].EmitTopLevelTest() {
		t.Errorf("checks[1].EmitTopLevelTest() = false, want true when emit_top_level_test is set")
	}

	t.Run("default_omits_top_level_test_and_extends_failure_reasons", func(t *testing.T) {
		summary := runtests.TestSummary{
			Tests: []runtests.TestDetails{
				{
					Name:   "failing_test",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						FailureReason: runtests.FailureReasonFromMessage("original failure"),
					},
				},
			},
		}
		to := TestingOutputs{
			TestSummary: &summary,
			Syslogs:     [][]byte{[]byte("line before\nERROR: default check error happened\nline after\n")},
			SwarmingSummary: &SwarmingTaskSummary{
				Results: &SwarmingRpcsTaskResult{
					TaskId:  "task-123",
					State:   "COMPLETED",
					Failure: true,
				},
			},
		}
		got, fm, err := RunChecks(checks[:1], &to, "")
		if err != nil {
			t.Fatalf("RunChecks failed: %v", err)
		}
		if len(got) != 0 {
			t.Errorf("RunChecks() returned %d top-level tests (%+v), want 0", len(got), got)
		}
		if fm.Result != runtests.FailureModePass || len(fm.Failures) != 0 {
			t.Errorf("failure_mode = %+v, want PASS with 0 failures", fm)
		}
		wantErrors := []*runtests.FailureReasonError{
			{Message: "original failure"},
			{Message: "ERROR: default check error happened"},
		}
		if diff := cmp.Diff(wantErrors, summary.Tests[0].FailureReason.Errors); diff != "" {
			t.Errorf("failing_test FailureReason.Errors diff (-want +got):\n%s", diff)
		}
	})

	t.Run("opt_in_emits_top_level_test_and_extends_failure_reasons", func(t *testing.T) {
		summary := runtests.TestSummary{
			Tests: []runtests.TestDetails{
				{
					Name:   "failing_test",
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						FailureReason: runtests.FailureReasonFromMessage("original failure"),
					},
				},
			},
		}
		to := TestingOutputs{
			TestSummary: &summary,
			Syslogs:     [][]byte{[]byte("ERROR: top level check error happened\n")},
			SwarmingSummary: &SwarmingTaskSummary{
				Results: &SwarmingRpcsTaskResult{
					TaskId:  "task-123",
					State:   "COMPLETED",
					Failure: true,
				},
			},
		}
		got, fm, err := RunChecks(checks[1:], &to, "")
		if err != nil {
			t.Fatalf("RunChecks failed: %v", err)
		}
		wantName := "testing_failure_mode/string_in_log/syslog.txt/top_level_check_error"
		if len(got) != 1 || got[0].Name != wantName {
			t.Fatalf("RunChecks() returned %+v, want single check %q", got, wantName)
		}
		if fm.Result != runtests.FailureModeFail || fm.Name != "string_in_log/syslog.txt/top_level_check_error" {
			t.Errorf("failure_mode = %+v, want FAIL for top_level_check_error", fm)
		}
		wantErrors := []*runtests.FailureReasonError{
			{Message: "original failure"},
			{Message: "ERROR: top level check error happened"},
		}
		if diff := cmp.Diff(wantErrors, summary.Tests[0].FailureReason.Errors); diff != "" {
			t.Errorf("failing_test FailureReason.Errors diff (-want +got):\n%s", diff)
		}
	})
}

func TestFastbootAndHealthCheckOrdering(t *testing.T) {
	tests := []struct {
		name           string
		serialLog      string
		log            string
		wantName       string
		skipPassedTask bool
	}{
		{
			name:     "target_specification_was_not_found_before_start_target_error",
			log:      "2026-10-16 14:34:25.309750 botanist: run.go:919: botanist ERROR: botanist failed: start target error: FFX command failed (ffx -v --machine json target flash --product-bundle obj/build/images/fuchsia/product_bundle): Target error: Target specification \"<target>\" was not found. Use `ffx target list` to list known targets, and use a different target query.: exit status 1\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/Target_specification_\"<target>\"_was_not_found",
		},
		{
			name:     "timed_out_writing_to_fastboot_interface_before_start_target_error",
			log:      "2026-10-16 14:30:17.000000 botanist: run.go:919: botanist ERROR: botanist failed: start target error: FFX command failed (ffx -v --machine json target flash --product-bundle obj/build/images/fuchsia/product_bundle): Fastboot interface error: Fastboot send error: timed out writing to fastboot interface: exit status 1\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/timed_out_writing_to_fastboot_interface",
		},
		{
			name:     "could_not_verify_upload_timed_out_before_start_target_error",
			log:      "2026-10-16 15:13:02.141111 botanist: run.go:919: botanist ERROR: botanist failed: start target error: FFX command failed (ffx target bootloader --product-bundle obj/build/images/fuchsia/product_bundle boot): Fastboot interface error: Fastboot error: Upload error: Could not verify upload: Timed out: exit status 1\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/Could_not_verify_upload:_Timed_out",
		},
		{
			name:     "failed_to_run_health_check_before_ffx_and_botanist_failed",
			log:      "2026-10-16 21:52:30.965358 botanist: run.go:919: botanist ERROR: botanist failed: failed to run health check: FFX command failed (ffx --config log.level=debug target wait -t 90): exit status 1\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/botanist_ERROR:_failed_to_run_health_check",
		},
		{
			name:     "failed_to_reconnect_to_target_before_botanist_failed",
			log:      "2026-10-16 21:55:00.000000 botanist: run.go:919: botanist ERROR: botanist failed: failed to reconnect to target: failed to resolve IP: context deadline exceeded\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/botanist_ERROR:_failed_to_reconnect_to_target",
		},
		{
			name:     "could_not_resolve_target_ip_address_before_botanist_failed",
			log:      "2026-10-17 17:19:50.123456 botanist: run.go:938: botanist ERROR: botanist failed: could not resolve target IP address for fuchsia-5254-0063-5e7a: context deadline exceeded after 14m0.002325799s\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/botanist_ERROR:_could_not_resolve_target_IP_address",
		},
		{
			name:     "cannot_connect_to_address_before_botanist_failed",
			log:      "2026-10-17 07:06:18.654321 botanist: run.go:938: botanist ERROR: botanist failed: cannot connect to address \"192.168.42.18:22\": ssh: handshake failed: ssh: unable to authenticate, attempted methods [none publickey], no supported methods remain\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/botanist_ERROR:_cannot_connect_to_address",
		},
		{
			name:           "ufs_cpp_driver_start_failed_before_ssh_timeout",
			serialLog:      "[00001.368] 03431:03433> [driver_manager.cm] ERROR: Failed to start driver 'driver/ufs-pdev.so' in driver host: ZX_ERR_INTERNAL\n",
			log:            "2026-10-20 14:43:39.297415 botanist: run.go:938: botanist ERROR: botanist failed: timed out trying to connect to ssh\n",
			wantName:       "testing_failure_mode/string_in_log/serial_log.txt/Failed_to_start_driver_'driver/ufs",
			skipPassedTask: true,
		},
		{
			name:           "ufs_cpp_driver_start_failed_on_second_boot_before_failed_to_run_health_check",
			serialLog:      "[00001.512] 03431:03433> [driver, ufs] INFO: Bind Success\n[00009.403] 03431:03433> [driver_manager.cm] ERROR: Failed to start driver 'driver/ufs-pdev.so' in driver host: ZX_ERR_TIMED_OUT\n",
			log:            "2026-10-20 14:52:30.965358 botanist: run.go:938: botanist ERROR: botanist failed: failed to run health check: FFX command failed (ffx --config log.level=debug target wait -t 90): exit status 1\n",
			wantName:       "testing_failure_mode/string_in_log/serial_log.txt/Failed_to_start_driver_'driver/ufs",
			skipPassedTask: true,
		},
		{
			name:           "ufs_rust_driver_start_failed_before_ssh_timeout",
			serialLog:      "[00001.368] 03431:03433> [driver_manager.cm] ERROR: Failed to start driver 'driver/ufs_rust.so' in driver host: ZX_ERR_TIMED_OUT\n",
			log:            "2026-10-20 14:43:39.297415 botanist: run.go:938: botanist ERROR: botanist failed: timed out trying to connect to ssh\n",
			wantName:       "testing_failure_mode/string_in_log/serial_log.txt/Failed_to_start_driver_'driver/ufs",
			skipPassedTask: true,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			checks, err := LoadChecksFromYAML(embeddedCheckConfigsYAML)
			if err != nil {
				t.Fatalf("LoadChecksFromYAML failed: %v", err)
			}
			var serialLogs [][]byte
			if tc.serialLog != "" {
				serialLogs = [][]byte{[]byte(tc.serialLog)}
			}
			for _, logOutput := range []string{
				tc.log,
				tc.log + "botanist ERROR: FFX command failed\n",
			} {
				to := TestingOutputs{
					SwarmingOutput: []byte(logOutput),
					SerialLogs:     serialLogs,
					SwarmingSummary: &SwarmingTaskSummary{
						Results: &SwarmingRpcsTaskResult{
							TaskId:  "abc",
							State:   "COMPLETED",
							Failure: true,
						},
					},
				}
				got, _, err := RunChecks(checks, &to, "")
				if err != nil {
					t.Fatalf("RunChecks failed: %v", err)
				}
				if len(got) != 1 {
					t.Fatalf("RunChecks returned %d results, want 1: %+v", len(got), got)
				}
				if got[0].Name != tc.wantName {
					t.Errorf("got check %q, want %q", got[0].Name, tc.wantName)
				}
			}
			if tc.skipPassedTask {
				// Omit SwarmingOutput so botanist checks without skip_passed_task do not fire.
				passedTo := TestingOutputs{
					SerialLogs:  serialLogs,
					TestSummary: &runtests.TestSummary{},
					SwarmingSummary: &SwarmingTaskSummary{
						Results: &SwarmingRpcsTaskResult{
							TaskId:  "abc",
							State:   "COMPLETED",
							Failure: false,
						},
					},
				}
				got, _, err := RunChecks(checks, &passedTo, "")
				if err != nil {
					t.Fatalf("RunChecks on passed task failed: %v", err)
				}
				if len(got) != 0 {
					t.Errorf("RunChecks on passed task returned %d results, want 0: %+v", len(got), got)
				}
			}
		})
	}
}

func TestGoCrashChecks(t *testing.T) {
	checks, err := LoadChecksFromYAML(embeddedCheckConfigsYAML)
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %v", err)
	}

	const (
		panicCheckName = "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/go_panic"
		fatalCheckName = "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/go_fatal_error"
	)

	tests := []struct {
		name              string
		log               string
		perTest           []TestLog
		failed            bool
		wantName          string
		wantFailureReason string
		wantTags          []build.TestTag
	}{
		{
			name:              "runtime nil pointer panic",
			log:               "panic: runtime error: invalid memory address or nil pointer dereference\n[signal SIGSEGV: segmentation violation code=0x1 addr=0x0 pc=0x1234]\n\ngoroutine 1 [running]:\nmain.main()\n",
			failed:            true,
			wantName:          panicCheckName,
			wantFailureReason: "panic: runtime error: invalid memory address or nil pointer dereference",
		},
		{
			name:              "closed channel panic",
			log:               "panic: send on closed channel\n\ngoroutine 18 [running]:\ngo.fuchsia.dev/fuchsia/tools/net/mdns.(*mDNS).Start.func1()\n",
			failed:            true,
			wantName:          panicCheckName,
			wantFailureReason: "panic: send on closed channel",
		},
		{
			name:              "explicit string panic",
			log:               "panic: unexpected invariant violation\n\ngoroutine 4 [running]:\ngo.fuchsia.dev/fuchsia/tools/botanist.foo()\n",
			failed:            true,
			wantName:          panicCheckName,
			wantFailureReason: "panic: unexpected invariant violation",
		},
		{
			name:              "prefixed subprocess panic",
			log:               "2026-10-20 10:00:00.000000 testrunner: panic: sync: negative WaitGroup counter\n2026-10-20 10:00:00.000001 testrunner: \n2026-10-20 10:00:00.000002 testrunner: goroutine 9 [running]:\n",
			failed:            true,
			wantName:          panicCheckName,
			wantFailureReason: "2026-10-20 10:00:00.000000 testrunner: panic: sync: negative WaitGroup counter",
		},
		{
			name:              "interleaved stderr mid-panic and mid-goroutine header",
			log:               "panic: 2026-10-09 15:55:01.929241 runtime error: invalid memory address or nil pointer dereference\n\n[signal SIGSEGV: segmentation violation code=0x1 addr=0x0 pc=0x85353a]\n\ngoroutine 7 [running2026-10-09 15:55:02.210465 botanist: packet from [fe80::1]\n]:\ngo.fuchsia.dev/fuchsia/tools/net/mdns.(*mDNS).Close(0xc00007c2a0)\n",
			failed:            true,
			wantName:          panicCheckName,
			wantFailureReason: "panic: 2026-10-09 15:55:01.929241 runtime error: invalid memory address or nil pointer dereference",
		},
		{
			name:              "concurrent map writes fatal error",
			log:               "fatal error: concurrent map writes\n\ngoroutine 7 [running]:\ngo.fuchsia.dev/fuchsia/tools/botanist.bar()\n",
			failed:            true,
			wantName:          fatalCheckName,
			wantFailureReason: "fatal error: concurrent map writes",
		},
		{
			name:              "all goroutines asleep deadlock fatal error",
			log:               "fatal error: all goroutines are asleep - deadlock!\n\ngoroutine 1 [chan receive]:\nmain.main()\n",
			failed:            true,
			wantName:          fatalCheckName,
			wantFailureReason: "fatal error: all goroutines are asleep - deadlock!",
		},
		{
			name:              "runtime stack system throw fatal error",
			log:               "fatal error: runtime: out of memory\n\nruntime stack:\nruntime.throw({0x1234, 0x15})\n",
			failed:            true,
			wantName:          fatalCheckName,
			wantFailureReason: "fatal error: runtime: out of memory",
		},
		{
			name:              "Go 1.22+ gp/m/mp goroutine header fatal error",
			log:               "fatal error: fault\n[signal SIGSEGV: segmentation violation code=0x1 addr=0x200000 pc=0x40e670]\n\ngoroutine 62 gp=0xc0004a9880 m=11 mp=0xc000680008 [running]:\nruntime.throw({0xce010c?, 0x861456?})\n",
			failed:            true,
			wantName:          fatalCheckName,
			wantFailureReason: "fatal error: fault",
		},
		{
			name:              "Go 1.22+ gp/m/mp goroutine header panic",
			log:               "panic: runtime error: index out of range [0] with length 0\n\ngoroutine 12 gp=0xc000102000 m=3 mp=0xc000050008 [running]:\nmain.main()\n",
			failed:            true,
			wantName:          panicCheckName,
			wantFailureReason: "panic: runtime error: index out of range [0] with length 0",
		},
		{
			name: "per-test panic attributes tag to running test",
			log:  "panic: slice bounds out of range\n\ngoroutine 3 [running]:\n",
			perTest: []TestLog{
				{
					TestName: "fuchsia-pkg://fuchsia.com/foo#meta/foo.cm",
					Bytes:    []byte("panic: slice bounds out of range\n\ngoroutine 3 [running]:\n"),
					FilePath: "foo/stdio.txt",
					Index:    0,
				},
			},
			failed:            true,
			wantName:          panicCheckName,
			wantFailureReason: "panic: slice bounds out of range",
			wantTags:          []build.TestTag{{Key: "test_name", Value: "fuchsia-pkg://fuchsia.com/foo#meta/foo.cm"}},
		},
		{
			name:     "passed task ignores unit test panic output",
			log:      "panic: expected test panic\n\ngoroutine 5 [running]:\n",
			failed:   false,
			wantName: "",
		},
		{
			name:     "single line mentioning goroutine and panic does not false positive",
			log:      "2026-10-20 10:00:00.000000 test: goroutine observed panic: synthetic message\n",
			failed:   true,
			wantName: "",
		},
		{
			name:     "non-Go panic without goroutine stack header does not false positive",
			log:      "2026-10-20 10:00:00.000000 device: panic: firmware assertion failed\nstack backtrace:\n  0: 0xffff0000\n",
			failed:   true,
			wantName: "",
		},
		{
			name:     "non-fatal error prefix at start of line does not trigger go_fatal_error",
			log:      "non-fatal error: transient glitch\n\ngoroutine 1 [running]:\n",
			failed:   true,
			wantName: "",
		},
		{
			name:     "prefixed non-fatal error does not trigger go_fatal_error",
			log:      "2026-10-20 10:00:00.000000 test: non-fatal error: transient glitch\n\ngoroutine 1 [running]:\n",
			failed:   true,
			wantName: "",
		},
		{
			name:     "prefixed non-panic does not trigger go_panic",
			log:      "2026-10-20 10:00:00.000000 test: non-panic: synthetic message\n\ngoroutine 1 [running]:\n",
			failed:   true,
			wantName: "",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			to := TestingOutputs{
				SwarmingOutput:        []byte(tc.log),
				SwarmingOutputPerTest: tc.perTest,
				SwarmingSummary: &SwarmingTaskSummary{
					Results: &SwarmingRpcsTaskResult{
						TaskId:  "task-123",
						State:   "COMPLETED",
						Failure: tc.failed,
					},
				},
			}
			got, _, err := RunChecks(checks, &to, "")
			if err != nil {
				t.Fatalf("RunChecks failed: %v", err)
			}
			if tc.wantName == "" {
				if len(got) != 0 {
					t.Errorf("expected no matches, got %+v", got)
				}
				return
			}
			if len(got) != 1 || got[0].Name != tc.wantName {
				t.Errorf("RunChecks() = %+v, want single check %q", got, tc.wantName)
				return
			}
			if diff := cmp.Diff(tc.wantTags, got[0].Tags); diff != "" {
				t.Errorf("Tags diff (-want +got):\n%s", diff)
			}
			if tc.wantFailureReason != "" {
				if got[0].TestResult.FailureReason == nil || len(got[0].TestResult.FailureReason.Errors) == 0 {
					t.Fatalf("expected FailureReason with error message, got: %+v", got[0].TestResult.FailureReason)
				}
				if gotReason := got[0].TestResult.FailureReason.Errors[0].Message; gotReason != tc.wantFailureReason {
					t.Errorf("FailureReason.Errors[0].Message = %q, want %q", gotReason, tc.wantFailureReason)
				}
			}
		})
	}
}

func TestRustTufErrorCheck(t *testing.T) {
	checks, err := LoadChecksFromYAML(embeddedCheckConfigsYAML)
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %v", err)
	}

	const (
		tufErrorCheckName = "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/rust_tuf_error"
		tufErrorLine      = "[00334.970744][pkg-resolver] WARN: failed to resolve fuchsia-pkg://example.com/just_meta_far: rust tuf error: metadata root at version 1 not found"
		passedTufTest     = "fuchsia-pkg://fuchsia.com/pkg-resolver-integration-tests#meta/metrics.cm"
		failedOtherTest   = "fuchsia-pkg://fuchsia.com/pkgctl-tests#meta/pkgctl-tests.cm"
	)

	t.Run("skips rust tuf error logged by passed test when another test fails", func(t *testing.T) {
		test0Log := tufErrorLine + "\n"
		test1Log := "unrelated failure\n"
		fullLog := test0Log + test1Log
		summary := runtests.TestSummary{
			Tests: []runtests.TestDetails{
				{
					Name:   passedTufTest,
					Status: runtests.TestSuccess,
				},
				{
					Name:   failedOtherTest,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						FailureReason: runtests.FailureReasonFromMessage("timed out"),
					},
				},
			},
		}
		to := TestingOutputs{
			TestSummary:    &summary,
			SwarmingOutput: []byte(fullLog),
			SwarmingOutputPerTest: []TestLog{
				{
					TestName: passedTufTest,
					Bytes:    []byte(test0Log),
					FilePath: "test0/stdio.txt",
					Index:    0,
				},
				{
					TestName: failedOtherTest,
					Bytes:    []byte(test1Log),
					FilePath: "test1/stdio.txt",
					Index:    len(test0Log),
				},
			},
			SwarmingSummary: &SwarmingTaskSummary{
				Results: &SwarmingRpcsTaskResult{
					TaskId:  "task-123",
					State:   "COMPLETED",
					Failure: true,
				},
			},
		}
		got, _, err := RunChecks(checks, &to, "")
		if err != nil {
			t.Fatalf("RunChecks failed: %v", err)
		}
		if len(got) != 0 {
			t.Errorf("expected no matches when rust tuf error is in a passed test, got %+v", got)
		}
		if gotErrors := summary.Tests[1].FailureReason.Errors; len(gotErrors) != 1 || gotErrors[0].Message != "timed out" {
			t.Errorf("sibling failing test FailureReason.Errors = %+v, want only original error", gotErrors)
		}
	})

	t.Run("matches and attributes rust tuf error when logged by failed test", func(t *testing.T) {
		test0Log := tufErrorLine + "\n"
		summary := runtests.TestSummary{
			Tests: []runtests.TestDetails{
				{
					Name:   failedOtherTest,
					Status: runtests.TestFailure,
					TestResult: runtests.TestResult{
						FailureReason: runtests.FailureReasonFromMessage("test failed"),
					},
				},
			},
		}
		to := TestingOutputs{
			TestSummary:    &summary,
			SwarmingOutput: []byte(test0Log),
			SwarmingOutputPerTest: []TestLog{
				{
					TestName: failedOtherTest,
					Bytes:    []byte(test0Log),
					FilePath: "test0/stdio.txt",
					Index:    0,
				},
			},
			SwarmingSummary: &SwarmingTaskSummary{
				Results: &SwarmingRpcsTaskResult{
					TaskId:  "task-123",
					State:   "COMPLETED",
					Failure: true,
				},
			},
		}
		got, _, err := RunChecks(checks, &to, "")
		if err != nil {
			t.Fatalf("RunChecks failed: %v", err)
		}
		if len(got) != 1 || got[0].Name != tufErrorCheckName {
			t.Fatalf("RunChecks() = %+v, want single check %q", got, tufErrorCheckName)
		}
		wantTags := []build.TestTag{{Key: "test_name", Value: failedOtherTest}}
		if diff := cmp.Diff(wantTags, got[0].Tags); diff != "" {
			t.Errorf("Tags diff (-want +got):\n%s", diff)
		}
		if gotErrors := summary.Tests[0].FailureReason.Errors; len(gotErrors) != 2 || gotErrors[1].Message != tufErrorLine {
			t.Errorf("failing test FailureReason.Errors = %+v, want enriched with %q", gotErrors, tufErrorLine)
		}
	})
}

func TestSerialSocketBrokenPipeCheck(t *testing.T) {
	checks, err := LoadChecksFromYAML(embeddedCheckConfigsYAML)
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %v", err)
	}

	const (
		brokenPipeLine  = "attempting to reconnect after error: failed to write to serial socket: write unix /tmp/serial.sock: write: broken pipe\n"
		brokenPipeCheck = "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/.sock:_write:_broken_pipe"
	)

	cases := []struct {
		name     string
		log      string
		failure  bool
		wantName string
	}{
		{
			name:     "skips passed task after recovery",
			log:      brokenPipeLine,
			failure:  false,
			wantName: "",
		},
		{
			name:     "yields to more specific Category 3 check when shard later fails",
			log:      brokenPipeLine + "botanist ERROR: Command exceeded timeout\n",
			failure:  true,
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/botanist_ERROR:_Command_exceeded_timeout",
		},
		{
			name:     "matches before Category 4 botanist failed catch-all",
			log:      brokenPipeLine + "botanist ERROR: botanist failed: failed to write to serial socket\n",
			failure:  true,
			wantName: brokenPipeCheck,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			to := TestingOutputs{
				SwarmingOutput: []byte(tc.log),
				TestSummary:    &runtests.TestSummary{},
				SwarmingSummary: &SwarmingTaskSummary{
					Results: &SwarmingRpcsTaskResult{
						TaskId:  "task-123",
						State:   "COMPLETED",
						Failure: tc.failure,
					},
				},
			}
			got, _, err := RunChecks(checks, &to, "")
			if err != nil {
				t.Fatalf("RunChecks failed: %v", err)
			}
			if tc.wantName == "" {
				if len(got) != 0 {
					t.Errorf("RunChecks() = %+v, want no matches", got)
				}
				return
			}
			if len(got) != 1 || got[0].Name != tc.wantName {
				t.Errorf("RunChecks() = %+v, want single check %q", got, tc.wantName)
			}
		})
	}
}

func TestCasDownloadChecks(t *testing.T) {
	checks, err := LoadChecksFromYAML(embeddedCheckConfigsYAML)
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %s", err)
	}

	tests := []struct {
		name         string
		log          string
		state        string
		wantName     string
		wantCategory runtests.FailureCategory
		wantDomain   runtests.InfraDomain
	}{
		{
			name:         "cas_no_space_left_on_device matches download ENOSPC on BOT_DIED",
			log:          "cas: failed to download files: write /b/s/w/ir/out/not-default/host_x64/rust-sysroot/bin/lib/rustlib/aarch64-unknown-linux-gnu/lib/libgimli-46c954fa569b58be.rmeta: no space left on device\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_no_space_left_on_device",
			wantCategory: runtests.CategoryInfra,
			wantDomain:   runtests.InfraDomainEnvironment,
		},
		{
			name:         "cas_no_space_left_on_device precedes cas_symlink_conflict on symlink ENOSPC",
			log:          "cas: failed to create symlink: symlink ../../../foo /b/s/w/ir/bar: no space left on device\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_no_space_left_on_device",
			wantCategory: runtests.CategoryInfra,
			wantDomain:   runtests.InfraDomainEnvironment,
		},
		{
			name:         "cas_no_space_left_on_device precedes cas_symlink_conflict on quoted symlink ENOSPC",
			log:          "cas: failed to create symlink \"out/not-default/bar\": symlink ../../../foo bar: no space left on device\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_no_space_left_on_device",
			wantCategory: runtests.CategoryInfra,
			wantDomain:   runtests.InfraDomainEnvironment,
		},
		{
			name:         "cas_no_space_left_on_device matches after earlier non-matching cas lines",
			log:          "replicas: 3\ncas: starting download\ncas: failed to write stats json: write /tmp/stats.json: no space left on device\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_no_space_left_on_device",
			wantCategory: runtests.CategoryInfra,
			wantDomain:   runtests.InfraDomainEnvironment,
		},
		{
			name:         "cas_symlink_conflict matches failed to create symlink on BOT_DIED",
			log:          "cas: failed to create symlink: symlink ../../../../../../tools /b/s/w/ir/out/not-default/gen/build/bazel/workspace/tools: file exists\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_symlink_conflict",
			wantCategory: runtests.CategorySystemOrTest,
		},
		{
			name:         "cas_symlink_conflict matches quoted failed to create symlink on BOT_DIED",
			log:          "cas: failed to create symlink \"out/not-default/gen/build/bazel/workspace/tools\": symlink ../../../../../../tools out/not-default/gen/build/bazel/workspace/tools: file exists\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_symlink_conflict",
			wantCategory: runtests.CategorySystemOrTest,
		},
		{
			name:         "cas_symlink_conflict matches failed to remove non-empty dir on BOT_DIED",
			log:          "cas: failed to remove existing output \"/b/s/w/ir/out/not-default/gen/build/bazel/output_base/external/fuchsia_sdk_common++fuchsia_build_config_ext+fuchsia_build_config/host_prebuilts/clang\": remove /b/s/w/ir/out/not-default/gen/build/bazel/output_base/external/fuchsia_sdk_common++fuchsia_build_config_ext+fuchsia_build_config/host_prebuilts/clang: directory not empty\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_symlink_conflict",
			wantCategory: runtests.CategorySystemOrTest,
		},
		{
			name:         "cas_symlink_conflict matches failed to remove existing directory on BOT_DIED",
			log:          "cas: failed to remove existing output \"out/not-default/gen/build/bazel/output_base/external/fuchsia_sdk_common++fuchsia_build_config_ext+fuchsia_build_config/host_prebuilts/clang\": path \"out/not-default/gen/build/bazel/output_base/external/fuchsia_sdk_common++fuchsia_build_config_ext+fuchsia_build_config/host_prebuilts/clang\" is a directory\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_symlink_conflict",
			wantCategory: runtests.CategorySystemOrTest,
		},
		{
			name:         "cas_symlink_conflict matches existing non-directory on BOT_DIED",
			log:          "cas: path \"out/not-default/host_prebuilts/clang\" exists and is not a directory\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_symlink_conflict",
			wantCategory: runtests.CategorySystemOrTest,
		},
		{
			name:         "cas_symlink_conflict matches after earlier non-matching cas lines",
			log:          "replicas: 3\ncas: starting download\ncas: failed to remove existing output \"/b/s/w/ir/foo\": remove /b/s/w/ir/foo: directory not empty\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_symlink_conflict",
			wantCategory: runtests.CategorySystemOrTest,
		},
		{
			name:         "cas_download_rpc_unavailable matches on BOT_DIED",
			log:          "cas: failed to download files: rpc error: code = Unavailable desc = connection reset by peer\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_download_rpc_unavailable",
			wantCategory: runtests.CategoryInfra,
			wantDomain:   runtests.InfraDomainEnvironment,
		},
		{
			name:         "cas_download_timeout matches on BOT_DIED",
			log:          "8948 2026-11-18 19:00:00.000 E: internal failure: timedout after 3000 seconds (cmd=/b/s/w/cczdnhum_6/cas download -digest abc/123)\n",
			state:        "BOT_DIED",
			wantName:     "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/cas_download_timeout",
			wantCategory: runtests.CategoryInfra,
			wantDomain:   runtests.InfraDomainEnvironment,
		},
		{
			name:     "cas checks do not match on COMPLETED",
			log:      "cas: failed to download files: write /b/s/w/ir/foo: no space left on device\ncas: failed to create symlink: file exists\ncas: failed to create symlink \"out/foo\": file exists\ncas: failed to remove existing output \"/b/s/w/ir/foo\": remove /b/s/w/ir/foo: directory not empty\ncas: failed to remove existing output \"out/foo\": path \"out/foo\" is a directory\ncas: path \"out/foo\" exists and is not a directory\ncas: failed to download files: rpc error: code = Unavailable\ninternal failure: timedout after 3000 seconds (cmd=/b/s/w/cas download)\n",
			state:    "COMPLETED",
			wantName: "",
		},
		{
			name:     "cas_no_space_left_on_device does not match non-cas or mid-line ENOSPC on BOT_DIED",
			log:      "write /tmp/foo: no space left on device\nreplicas: write /tmp/bar: no space left on device\nfoo cas: write /tmp/baz: no space left on device\n",
			state:    "BOT_DIED",
			wantName: "",
		},
		{
			name:     "cas_no_space_left_on_device does not match across newlines on BOT_DIED",
			log:      "cas: failed to download files: context canceled\nwrite /tmp/foo: no space left on device\n",
			state:    "BOT_DIED",
			wantName: "",
		},
		{
			name:     "cas_symlink_conflict does not match non-conflict remove errors or unrelated dir errors on BOT_DIED",
			log:      "cas: failed to remove existing output \"/b/s/w/ir/foo\": remove /b/s/w/ir/foo: permission denied\ncas: failed to remove existing output \"/b/s/w/ir/bar\": remove /b/s/w/ir/bar: read-only file system\ncas: failed to create directory \"out/foo\": permission denied\ncas: failed to clean cache dir: remove /b/s/cas_cache/tmp: directory not empty\ncas: failed to clean cache dir: path \"/b/s/cas_cache/tmp\" is a directory\ncas: failed to clean cache dir: path \"/b/s/cas_cache/tmp\" exists and is not a directory\n",
			state:    "BOT_DIED",
			wantName: "",
		},
		{
			name:     "cas_symlink_conflict does not match non-cas or mid-line errors on BOT_DIED",
			log:      "foo cas: failed to create symlink: file exists\nfoo cas: failed to create symlink \"out/foo\": file exists\nfoo cas: failed to remove existing output \"/b/s/w/ir/foo\": remove /b/s/w/ir/foo: directory not empty\nfoo cas: failed to remove existing output \"out/foo\": path \"out/foo\" is a directory\nfoo cas: path \"out/foo\" exists and is not a directory\nreplicas: failed to remove existing output \"/b/s/w/ir/foo\": directory not empty\n",
			state:    "BOT_DIED",
			wantName: "",
		},
		{
			name:     "cas_symlink_conflict does not match across newlines on BOT_DIED",
			log:      "cas: failed to remove existing output \"/b/s/w/ir/foo\": permission denied\nremove /b/s/w/ir/bar: directory not empty\ncas: failed to remove existing output \"out/foo\": permission denied\npath \"out/bar\" is a directory\ncas: path \"out/foo\n\" exists and is not a directory\n",
			state:    "BOT_DIED",
			wantName: "",
		},
		{
			name:     "cas_download_timeout does not match non-cas command on BOT_DIED",
			log:      "8948 2026-11-18 19:00:00.000 E: internal failure: timedout after 3000 seconds (cmd=/b/s/w/cipd ensure -root /b/s/w/ir)\n",
			state:    "BOT_DIED",
			wantName: "",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			to := TestingOutputs{
				SwarmingOutput: []byte(tc.log),
				SwarmingSummary: &SwarmingTaskSummary{
					Results: &SwarmingRpcsTaskResult{
						State:   tc.state,
						Failure: true,
					},
				},
			}
			got, fm, err := RunChecks(checks, &to, "")
			if err != nil {
				t.Fatalf("RunChecks failed: %s", err)
			}
			if tc.wantName == "" {
				if len(got) != 0 {
					t.Errorf("RunChecks returned %d results, want 0: %+v", len(got), got)
				}
				return
			}
			if len(got) != 1 || got[0].Name != tc.wantName {
				t.Fatalf("RunChecks = %+v, want single check %q", got, tc.wantName)
			}
			if fm.Category != tc.wantCategory {
				t.Errorf("failure_mode.Category = %q, want %q", fm.Category, tc.wantCategory)
			}
			if tc.wantDomain != "" && (fm.Infra == nil || fm.Infra.Domain != tc.wantDomain) {
				t.Errorf("failure_mode.Infra = %+v, want Domain=%q", fm.Infra, tc.wantDomain)
			}
		})
	}
}

func TestX86PageTableDestroyPanicCheck(t *testing.T) {
	checks, err := LoadChecksFromYAML(embeddedCheckConfigsYAML)
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %s", err)
	}

	tests := []struct {
		name     string
		serial   string
		wantName string
	}{
		{
			name: "rust x86 page table destroy panic precedes generic kernel panic",
			serial: "ZIRCON KERNEL PANIC\n" +
				"destroy() called on page table with entry 0x639d8027 still present at index 0; aspace size: 140737486254080, is_shared: false\n",
			wantName: "testing_failure_mode/string_in_log/serial_log.txt/called_on_page_table_with_entry",
		},
		{
			name: "cpp x86 page table destroy panic precedes generic kernel panic",
			serial: "ZIRCON KERNEL PANIC\n" +
				"Destroy() called on page table with entry 0x5ead5027 still present at index 5; aspace size: 140737486254080, is_shared_: 0\n",
			wantName: "testing_failure_mode/string_in_log/serial_log.txt/called_on_page_table_with_entry",
		},
		{
			name:     "unrelated kernel panic still matches ZIRCON_KERNEL_PANIC",
			serial:   "ZIRCON KERNEL PANIC\nunhandled page fault, halting\n",
			wantName: "testing_failure_mode/string_in_log/serial_log.txt/ZIRCON_KERNEL_PANIC",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			to := TestingOutputs{
				SerialLogs: [][]byte{[]byte(tc.serial)},
				SwarmingSummary: &SwarmingTaskSummary{
					Results: &SwarmingRpcsTaskResult{
						State:   "COMPLETED",
						Failure: true,
					},
				},
			}
			got, fm, err := RunChecks(checks, &to, "")
			if err != nil {
				t.Fatalf("RunChecks failed: %s", err)
			}
			if len(got) != 1 || got[0].Name != tc.wantName {
				t.Fatalf("RunChecks = %+v, want single check %q", got, tc.wantName)
			}
			if fm.Category != runtests.CategorySystemOrTest {
				t.Errorf("failure_mode.Category = %q, want %q", fm.Category, runtests.CategorySystemOrTest)
			}
		})
	}
}

func TestDriverHostPanicCheck(t *testing.T) {
	checks, err := LoadChecksFromYAML(embeddedCheckConfigsYAML)
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %s", err)
	}

	const (
		serialCheckName = "testing_failure_mode/string_in_log/serial_log.txt/driver_host_panic"
		syslogCheckName = "testing_failure_mode/string_in_log/syslog.txt/driver_host_panic"
		serialPanicLine = "[00004.571] 09650:17754> [driver_host, driver] ERROR: PANIC info=panicked at ../../src/storage/lib/mapping/src/protocol.rs:317:13:"
		syslogPanicLine = "2026-12-01 00:00:00.000000 [00004.571][driver-hosts:driver-host-1][driver_host,driver] ERROR: [src/foo.rs(42)] PANIC info=panicked at src/foo.rs:42:5:"
	)

	tests := []struct {
		name               string
		serialLog          string
		syslog             string
		swarmingLog        string
		failure            bool
		testSummary        *runtests.TestSummary
		wantName           string
		wantFailureMessage string
	}{
		{
			name:               "serial panic takes precedence over driver_host_crashed_reboot and ssh timeout",
			serialLog:          serialPanicLine + "\n[00004.590] 03431:03433> [driver_manager.cm] ERROR: driver host crashed. Rebooting system.\n",
			swarmingLog:        "2026-12-01 00:00:00.000000 botanist: run.go:850: botanist ERROR: botanist failed: timed out trying to connect to ssh\n",
			failure:            true,
			wantName:           serialCheckName,
			wantFailureMessage: serialPanicLine,
		},
		{
			name:               "archivist syslog panic matches",
			syslog:             syslogPanicLine + "\n",
			failure:            true,
			wantName:           syslogCheckName,
			wantFailureMessage: syslogPanicLine,
		},
		{
			name:      "non-panic driver_host errors do not match",
			serialLog: "[00004.571] 09650:17754> [driver_host, driver] ERROR: Failed to start driver\n[00004.572] 09650:17754> [driver_host, driver] ERROR: PANIC_RECOVERY info=ignored\n[00004.573] 09650:17754> [driver_host, driver] ERROR: PANIC without structured key\n",
			syslog:    "2026-12-01 00:00:00.000000 [00004.571][driver-hosts:driver-host-1][driver_host,driver] ERROR: Failed to start driver\n",
			failure:   true,
			wantName:  "",
		},
		{
			name:      "skips when task completed and all tests passed",
			serialLog: serialPanicLine + "\n",
			syslog:    syslogPanicLine + "\n",
			failure:   false,
			testSummary: &runtests.TestSummary{
				Tests: []runtests.TestDetails{
					{
						Name:   "fuchsia-pkg://fuchsia.com/driver-host-test#meta/driver-host-test.cm",
						Status: runtests.TestSuccess,
					},
				},
			},
			wantName: "",
		},
		{
			name:      "skips when task completed and all tests passed or exonerated",
			serialLog: serialPanicLine + "\n",
			syslog:    syslogPanicLine + "\n",
			failure:   false,
			testSummary: &runtests.TestSummary{
				Tests: []runtests.TestDetails{
					{
						Name:   "fuchsia-pkg://fuchsia.com/passing-test#meta/passing-test.cm",
						Status: runtests.TestSuccess,
					},
					{
						Name:   "fuchsia-pkg://fuchsia.com/exonerated-test#meta/exonerated-test.cm",
						Status: runtests.TestExonerated,
					},
				},
			},
			wantName: "",
		},
		{
			name:      "matches on completed task when a test failed",
			serialLog: serialPanicLine + "\n",
			failure:   false,
			testSummary: &runtests.TestSummary{
				Tests: []runtests.TestDetails{
					{
						Name:   "fuchsia-pkg://fuchsia.com/driver-host-test#meta/driver-host-test.cm",
						Status: runtests.TestFailure,
					},
				},
			},
			wantName:           serialCheckName,
			wantFailureMessage: serialPanicLine,
		},
		{
			name:      "matches on completed task when exonerated and failed tests exist",
			serialLog: serialPanicLine + "\n",
			failure:   false,
			testSummary: &runtests.TestSummary{
				Tests: []runtests.TestDetails{
					{
						Name:   "fuchsia-pkg://fuchsia.com/exonerated-test#meta/exonerated-test.cm",
						Status: runtests.TestExonerated,
					},
					{
						Name:   "fuchsia-pkg://fuchsia.com/driver-host-test#meta/driver-host-test.cm",
						Status: runtests.TestFailure,
					},
				},
			},
			wantName:           serialCheckName,
			wantFailureMessage: serialPanicLine,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			to := TestingOutputs{
				SwarmingOutput: []byte(tc.swarmingLog),
				TestSummary:    tc.testSummary,
				SwarmingSummary: &SwarmingTaskSummary{
					Results: &SwarmingRpcsTaskResult{
						TaskId:  "task-123",
						State:   "COMPLETED",
						Failure: tc.failure,
					},
				},
			}
			if tc.serialLog != "" {
				to.SerialLogs = [][]byte{[]byte(tc.serialLog)}
			}
			if tc.syslog != "" {
				to.Syslogs = [][]byte{[]byte(tc.syslog)}
			}

			got, fm, err := RunChecks(checks, &to, "")
			if err != nil {
				t.Fatalf("RunChecks failed: %s", err)
			}
			if tc.wantName == "" {
				if len(got) != 0 {
					t.Errorf("RunChecks returned %d results, want 0: %+v", len(got), got)
				}
				return
			}
			if len(got) != 1 || got[0].Name != tc.wantName {
				t.Fatalf("RunChecks = %+v, want single check %q", got, tc.wantName)
			}
			if fm.Category != runtests.CategorySystemOrTest {
				t.Errorf("failure_mode.Category = %q, want %q", fm.Category, runtests.CategorySystemOrTest)
			}
			if len(fm.Failures) != 1 || fm.Failures[0].FailureMessage != tc.wantFailureMessage {
				t.Errorf("failure_mode.Failures = %+v, want single FailureMessage %q", fm.Failures, tc.wantFailureMessage)
			}
			if got[0].TestResult.FailureReason == nil || len(got[0].TestResult.FailureReason.Errors) != 1 || got[0].TestResult.FailureReason.Errors[0].Message != tc.wantFailureMessage {
				t.Errorf("TestDetails.FailureReason = %+v, want %q", got[0].TestResult.FailureReason, tc.wantFailureMessage)
			}
		})
	}
}

func TestEmulatorInvocationErrorCheck(t *testing.T) {
	checks, err := LoadChecksFromYAML(embeddedCheckConfigsYAML)
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %s", err)
	}

	const (
		tuntapCheckName         = "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/The_Tun/Tap_interface_'qemu'_exists,_but_it's_in_use_by_another_process"
		invocationExitCheckName = "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/invocation_error:_exit_status"
	)

	for _, tc := range []struct {
		name         string
		log          string
		failure      bool
		wantName     string
		wantCategory runtests.FailureCategory
	}{
		{
			name: "tuntap_in_use precedes invocation error exit status",
			log: "The Tun/Tap interface 'qemu' exists, but it's in use by another process.\n" +
				"2026-10-01 19:53:55.445836 botanist: run.go:839: botanist ERROR: botanist failed: target fuchsia-5254-1234-1234 failed: qemu-system-x86_64 invocation error: exit status 1\n",
			failure:      true,
			wantName:     tuntapCheckName,
			wantCategory: runtests.CategoryInfra,
		},
		{
			name:         "exit status invocation error precedes botanist failed",
			log:          "2026-10-01 19:53:55.445836 botanist: run.go:839: botanist ERROR: botanist failed: target fuchsia-5254-1234-1234 failed: qemu-system-x86_64 invocation error: exit status 1\n",
			failure:      true,
			wantName:     invocationExitCheckName,
			wantCategory: runtests.CategoryInfraOrSystem,
		},
		{
			name:    "skips when task passed",
			log:     "qemu-system-x86_64 invocation error: exit status 1\n",
			failure: false,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			to := TestingOutputs{
				SwarmingOutput: []byte(tc.log),
				SwarmingSummary: &SwarmingTaskSummary{
					Results: &SwarmingRpcsTaskResult{
						TaskId:  "abc",
						State:   "COMPLETED",
						Failure: tc.failure,
					},
				},
			}
			got, fm, err := RunChecks(checks, &to, "")
			if err != nil {
				t.Fatalf("RunChecks() failed: %v", err)
			}
			if tc.wantName == "" {
				if len(got) != 0 {
					t.Errorf("RunChecks() returned %d results, want 0: %+v", len(got), got)
				}
				return
			}
			if len(got) != 1 || got[0].Name != tc.wantName {
				t.Fatalf("RunChecks() = %+v, want single check %q", got, tc.wantName)
			}
			if fm.Category != tc.wantCategory {
				t.Errorf("failure_mode.Category = %q, want %q", fm.Category, tc.wantCategory)
			}
		})
	}
}

func TestBotanistPhaseFallbackChecks(t *testing.T) {
	checks, err := LoadChecksFromYAML(embeddedCheckConfigsYAML)
	if err != nil {
		t.Fatalf("LoadChecksFromYAML failed: %v", err)
	}

	testCases := []struct {
		name     string
		log      string
		wantName string
	}{
		{
			name:     "environment_and_tools fallback",
			log:      "2026-10-26 16:00:00.000000 botanist: run.go:898: botanist ERROR: botanist failed: [phase=environment_and_tools] some unhandled infra error\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/botanist_ERROR:_[phase=environment_and_tools]",
		},
		{
			name:     "target_boot fallback",
			log:      "2026-10-26 16:00:00.000000 botanist: run.go:898: botanist ERROR: botanist failed: [phase=target_boot] some unhandled boot error\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/botanist_ERROR:_[phase=target_boot]",
		},
		{
			name:     "target_connectivity fallback",
			log:      "2026-10-26 16:00:00.000000 botanist: run.go:898: botanist ERROR: botanist failed: [phase=target_connectivity] some unhandled ssh error\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/botanist_ERROR:_[phase=target_connectivity]",
		},
		{
			name:     "test_execution fallback",
			log:      "2026-10-26 16:00:00.000000 botanist: run.go:898: botanist ERROR: botanist failed: [phase=test_execution] some unhandled runner error\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/botanist_ERROR:_[phase=test_execution]",
		},
		{
			name:     "specific check takes precedence over phase fallback",
			log:      "2026-10-26 16:00:00.000000 botanist: run.go:898: botanist ERROR: botanist failed: [phase=target_connectivity] failed to reconnect to target: connection refused\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/botanist_ERROR:_failed_to_reconnect_to_target",
		},
		{
			name:     "untagged failure falls back to generic botanist failed check",
			log:      "2026-10-26 16:00:00.000000 botanist: run.go:890: botanist ERROR: botanist failed: unexpected internal error\n",
			wantName: "testing_failure_mode/string_in_log/infra_and_test_std_and_klog.txt/botanist_ERROR:_botanist_failed",
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			to := TestingOutputs{
				SwarmingOutput: []byte(tc.log),
				SwarmingSummary: &SwarmingTaskSummary{
					Results: &SwarmingRpcsTaskResult{
						TaskId:  "abc",
						State:   "COMPLETED",
						Failure: true,
					},
				},
			}
			got, _, err := RunChecks(checks, &to, "")
			if err != nil {
				t.Fatalf("RunChecks failed: %v", err)
			}
			if len(got) != 1 {
				t.Fatalf("RunChecks returned %d results, want 1: %+v", len(got), got)
			}
			if got[0].Name != tc.wantName {
				t.Errorf("got check %q, want %q", got[0].Name, tc.wantName)
			}
		})
	}
}
