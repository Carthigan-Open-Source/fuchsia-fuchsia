// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package covargs

import (
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"testing"

	"go.fuchsia.dev/fuchsia/tools/debug/covargs/api/llvm"
	"go.fuchsia.dev/fuchsia/tools/debug/covargs/api/third_party/codecoverage"
)

// The data below were collected from the following program which is the
// canonical examples given on the Clang Source-based Code Coverage page [1]:
//
//   #define BAR(x) ((x) || (x))
//   template <typename T> void foo(T x) {
//     for (unsigned I = 0; I < 10; ++I) { BAR(I); }
//     if (false)
//       for (unsigned J = 0; J < 10; ++J) { BAR(J); }
//   }
//   int main() {
//     foo<int>(0);
//     foo<float>(0);
//     return 0;
//   }
//
// [1] https://clang.llvm.org/docs/SourceBasedCodeCoverage.html

func TestConversion(t *testing.T) {
	var testExport = &llvm.Export{
		Data: []llvm.Data{
			{
				Files: []llvm.File{
					{
						Filename: "/path/to/fuchsia/src/test.cc",
						Segments: []llvm.Segment{
							{1, 16, 20, true, true, false},
							{1, 17, 20, true, true, false},
							{1, 20, 20, true, false, false},
							{1, 24, 2, true, true, false},
							{1, 27, 20, true, false, false},
							{1, 28, 0, false, false, false},
							{2, 37, 2, true, true, false},
							{3, 24, 22, true, true, false},
							{3, 30, 2, true, false, false},
							{3, 32, 20, true, true, false},
							{3, 35, 2, true, false, false},
							{3, 36, 20, true, false, false},
							{3, 37, 20, true, true, false},
							{3, 39, 20, true, true, false},
							{3, 42, 20, true, false, false},
							{3, 48, 2, true, false, false},
							{4, 7, 2, true, true, false},
							{4, 12, 2, true, false, false},
							{4, 13, 0, true, false, true},
							{5, 5, 0, true, true, false},
							{5, 26, 0, true, true, false},
							{5, 32, 0, true, false, false},
							{5, 34, 0, true, true, false},
							{5, 37, 0, true, false, false},
							{5, 39, 0, true, true, false},
							{5, 41, 0, true, true, false},
							{5, 44, 0, true, false, false},
							{5, 50, 2, true, false, false},
							{6, 2, 0, false, false, false},
							{7, 12, 1, true, true, false},
							{11, 2, 0, false, false, false},
						},
						Summary: llvm.Summary{
							Functions: llvm.Counts{
								Count:   2,
								Covered: 2,
								Percent: 100,
							},
							Instantiations: llvm.Counts{
								Count:   3,
								Covered: 3,
								Percent: 100,
							},
							Lines: llvm.Counts{
								Count:   10,
								Covered: 9,
								Percent: 90,
							},
							Regions: llvm.Counts{
								Count:      16,
								Covered:    9,
								NotCovered: 7,
								Percent:    56.25,
							},
							Branches: llvm.Counts{
								Count:   12,
								Covered: 5,
								Percent: 41.66,
							},
						},
					},
				},
				Totals: llvm.Summary{
					Functions: llvm.Counts{
						Count:   2,
						Covered: 2,
						Percent: 100,
					},
					Instantiations: llvm.Counts{
						Count:   3,
						Covered: 3,
						Percent: 100,
					},
					Lines: llvm.Counts{
						Count:   10,
						Covered: 9,
						Percent: 90,
					},
					Regions: llvm.Counts{
						Count:      16,
						Covered:    9,
						NotCovered: 7,
						Percent:    56.25,
					},
					Branches: llvm.Counts{
						Count:   12,
						Covered: 5,
						Percent: 41.66,
					},
				},
			},
		},
		Type:    "llvm.coverage.json.export",
		Version: "2.0.0",
	}

	var testFiles = []*codecoverage.File{
		{
			Path: "//src/test.cc",
			Lines: []*codecoverage.LineRange{
				{
					First: int32(1),
					Last:  int32(1),
					Count: int64(20),
				},
				{
					First: int32(2),
					Last:  int32(2),
					Count: int64(2),
				},
				{
					First: int32(3),
					Last:  int32(3),
					Count: int64(22),
				},
				{
					First: int32(4),
					Last:  int32(4),
					Count: int64(2),
				},
				{
					First: int32(5),
					Last:  int32(5),
				},
				{
					First: int32(6),
					Last:  int32(6),
					Count: int64(2),
				},
				{
					First: int32(7),
					Last:  int32(11),
					Count: int64(1),
				},
			},
			UncoveredBlocks: []*codecoverage.ColumnRanges{
				{
					Line: int32(4),
					Ranges: []*codecoverage.ColumnRange{
						{
							First: int32(13),
							Last:  int32(-1),
						},
					},
				},
			},
			Summaries: []*codecoverage.Metric{
				{
					Name:    "function",
					Covered: int32(2),
					Total:   int32(2),
				},
				{
					Name:    "region",
					Covered: int32(9),
					Total:   int32(16),
				},
				{
					Name:    "line",
					Covered: int32(9),
					Total:   int32(10),
				},
				{
					Name:    "branch",
					Covered: int32(5),
					Total:   int32(12),
				},
			},
		},
	}

	// We pass an empty diff mapping to avoid invoking Git.
	files, err := ConvertFiles(testExport, "/path/to/fuchsia", &DiffMapping{})
	if err != nil {
		t.Fatal(err)
	}

	if !reflect.DeepEqual(files, testFiles) {
		t.Error("expected", testFiles, "but got", files)
	}
}

func TestSummary(t *testing.T) {
	var testFiles = []*codecoverage.File{
		{
			Path: "//src/test1.cc",
			Lines: []*codecoverage.LineRange{
				{
					First: int32(1),
					Last:  int32(1),
					Count: int64(20),
				},
				{
					First: int32(2),
					Last:  int32(2),
					Count: int64(2),
				},
				{
					First: int32(3),
					Last:  int32(3),
					Count: int64(22),
				},
				{
					First: int32(4),
					Last:  int32(4),
					Count: int64(2),
				},
				{
					First: int32(5),
					Last:  int32(5),
				},
				{
					First: int32(6),
					Last:  int32(6),
					Count: int64(2),
				},
				{
					First: int32(7),
					Last:  int32(11),
					Count: int64(1),
				},
			},
			UncoveredBlocks: []*codecoverage.ColumnRanges{
				{
					Line: int32(4),
					Ranges: []*codecoverage.ColumnRange{
						{
							First: int32(13),
							Last:  int32(-1),
						},
					},
				},
			},
			Summaries: []*codecoverage.Metric{
				{
					Name:    "function",
					Covered: int32(2),
					Total:   int32(2),
				},
				{
					Name:    "region",
					Covered: int32(9),
					Total:   int32(16),
				},
				{
					Name:    "line",
					Covered: int32(9),
					Total:   int32(10),
				},
				{
					Name:    "branch",
					Covered: int32(5),
					Total:   int32(12),
				},
			},
		},
		{
			Path: "//src/test2.cc",
			Lines: []*codecoverage.LineRange{
				{
					First: int32(1),
					Last:  int32(1),
					Count: int64(20),
				},
				{
					First: int32(2),
					Last:  int32(2),
					Count: int64(2),
				},
				{
					First: int32(3),
					Last:  int32(3),
					Count: int64(22),
				},
				{
					First: int32(4),
					Last:  int32(4),
					Count: int64(2),
				},
				{
					First: int32(5),
					Last:  int32(5),
				},
				{
					First: int32(6),
					Last:  int32(6),
					Count: int64(2),
				},
				{
					First: int32(7),
					Last:  int32(11),
					Count: int64(1),
				},
			},
			UncoveredBlocks: []*codecoverage.ColumnRanges{
				{
					Line: int32(4),
					Ranges: []*codecoverage.ColumnRange{
						{
							First: int32(13),
							Last:  int32(-1),
						},
					},
				},
			},
			Summaries: []*codecoverage.Metric{
				{
					Name:    "function",
					Covered: int32(2),
					Total:   int32(2),
				},
				{
					Name:    "region",
					Covered: int32(9),
					Total:   int32(16),
				},
				{
					Name:    "line",
					Covered: int32(9),
					Total:   int32(10),
				},
				{
					Name:    "branch",
					Covered: int32(5),
					Total:   int32(12),
				},
			},
		},
	}

	var testDirs = []*codecoverage.GroupCoverageSummary{
		{
			Path: "//",
			Dirs: []*codecoverage.CoverageSummary{
				{
					Name: "src/",
					Path: "//src/",
					Summaries: []*codecoverage.Metric{
						{
							Name:    "function",
							Covered: int32(4),
							Total:   int32(4),
						},
						{
							Name:    "region",
							Covered: int32(18),
							Total:   int32(32),
						},
						{
							Name:    "line",
							Covered: int32(18),
							Total:   int32(20),
						},
						{
							Name:    "branch",
							Covered: int32(10),
							Total:   int32(24),
						},
					},
				},
			},
			Summaries: []*codecoverage.Metric{
				{
					Name:    "function",
					Covered: int32(4),
					Total:   int32(4),
				},
				{
					Name:    "region",
					Covered: int32(18),
					Total:   int32(32),
				},
				{
					Name:    "line",
					Covered: int32(18),
					Total:   int32(20),
				},
				{
					Name:    "branch",
					Covered: int32(10),
					Total:   int32(24),
				},
			},
		},
		{
			Path: "//src/",
			Files: []*codecoverage.CoverageSummary{
				{
					Name: "test1.cc",
					Path: "//src/test1.cc",
					Summaries: []*codecoverage.Metric{
						{
							Name:    "function",
							Covered: int32(2),
							Total:   int32(2),
						},
						{
							Name:    "region",
							Covered: int32(9),
							Total:   int32(16),
						},
						{
							Name:    "line",
							Covered: int32(9),
							Total:   int32(10),
						},
						{
							Name:    "branch",
							Covered: int32(5),
							Total:   int32(12),
						},
					},
				},
				{
					Name: "test2.cc",
					Path: "//src/test2.cc",
					Summaries: []*codecoverage.Metric{
						{
							Name:    "function",
							Covered: int32(2),
							Total:   int32(2),
						},
						{
							Name:    "region",
							Covered: int32(9),
							Total:   int32(16),
						},
						{
							Name:    "line",
							Covered: int32(9),
							Total:   int32(10),
						},
						{
							Name:    "branch",
							Covered: int32(5),
							Total:   int32(12),
						},
					},
				},
			},
			Summaries: []*codecoverage.Metric{
				{
					Name:    "function",
					Covered: int32(4),
					Total:   int32(4),
				},
				{
					Name:    "region",
					Covered: int32(18),
					Total:   int32(32),
				},
				{
					Name:    "line",
					Covered: int32(18),
					Total:   int32(20),
				},
				{
					Name:    "branch",
					Covered: int32(10),
					Total:   int32(24),
				},
			},
		},
	}

	var testSummaries = []*codecoverage.Metric{
		{
			Name:    "function",
			Covered: int32(4),
			Total:   int32(4),
		},
		{
			Name:    "region",
			Covered: int32(18),
			Total:   int32(32),
		},
		{
			Name:    "line",
			Covered: int32(18),
			Total:   int32(20),
		},
		{
			Name:    "branch",
			Covered: int32(10),
			Total:   int32(24),
		},
	}

	dirs, summaries := ComputeSummaries(testFiles)

	if !reflect.DeepEqual(dirs, testDirs) {
		t.Error("expected", testDirs, "but got", dirs)
	}
	if !reflect.DeepEqual(summaries, testSummaries) {
		t.Error("expected", testSummaries, "but got", summaries)
	}
}

func TestSave(t *testing.T) {
	tests := []struct {
		numFiles   int
		shardSize  int
		numShards  int
		fileShards []string
	}{
		{1, 1, 0, nil},
		{3, 3, 0, nil},
		{6, 3, 2, []string{"files1.json.gz", "files2.json.gz"}},
		{8, 3, 3, []string{"files1.json.gz", "files2.json.gz", "files3.json.gz"}},
	}

	for i, tt := range tests {
		t.Run(strconv.Itoa(i), func(t *testing.T) {
			testDir := t.TempDir()
			var files []*codecoverage.File
			for i := 0; i < tt.numFiles; i++ {
				files = append(files, &codecoverage.File{
					Path:            fmt.Sprintf("//test%d.cc", i+1),
					Lines:           []*codecoverage.LineRange{},
					UncoveredBlocks: []*codecoverage.ColumnRanges{},
					Summaries: []*codecoverage.Metric{
						{
							Name:    "function",
							Covered: 0,
							Total:   0,
						},
						{
							Name:    "region",
							Covered: 0,
							Total:   0,
						},
						{
							Name:    "line",
							Covered: 0,
							Total:   0,
						},
						{
							Name:    "branch",
							Covered: 0,
							Total:   0,
						},
					},
				})
			}

			report, err := SaveReport(files, tt.shardSize, testDir)
			if err != nil {
				t.Error("unexpected error", err)
			}

			if tt.numShards > 0 {
				if numShards := len(report.FileShards); numShards != tt.numShards {
					t.Error("expected", tt.numShards, "but got", numShards)
				}
				if !reflect.DeepEqual(report.FileShards, tt.fileShards) {
					t.Error("expected", tt.fileShards, "but got", report.FileShards)
				}
			} else {
				if numFiles := len(report.Files); numFiles != tt.numFiles {
					t.Error("expected", tt.numFiles, "but got", numFiles)
				}
			}
		})
	}
}

func TestParseGitDiffMapping(t *testing.T) {
	// Simulate git diff -U0 <rebased> <unrebased> covering:
	// 1. src/test.cc:
	//    - deletion hunk @@ -3,3 +2,0 @@ (upstream inserted 3 lines at 3..5)
	//    - single-line replacement hunk @@ -10 +7,2 @@ (1 line in rebased was 2 lines in unrebased)
	//    - pure insertion hunk @@ -12,0 +11,2 @@ (upstream deleted 2 lines after line 12)
	// 2. src/upstream_added.cc: present in rebased (--- a/...), absent in unrebased (+++ /dev/null),
	//    and present in maxLines -> mapped to an empty LineMapping so lines are dropped.
	// 3. src/upstream_deleted.cc: absent in rebased (--- /dev/null), present in unrebased (+++ b/...)
	//    -> omitted from mapping.
	// 4. src/untracked_upstream.cc & src/untracked_added.cc: not in maxLines -> skipped.
	diff := `diff --git a/src/test.cc b/src/test.cc
index 1111111..2222222 100644
--- a/src/test.cc
+++ b/src/test.cc
@@ -3,3 +2,0 @@
-int upstream_a = 1;
-int upstream_b = 2;
-int upstream_c = 3;
+@@ fake header-like line inside hunk
+++ b/src/should_be_ignored.cc
@@ -10 +7,2 @@
-int rebased_single = 1;
+int unrebased_one = 1;
+int unrebased_two = 2;
@@ -12,0 +11,2 @@
+int upstream_deleted_1 = 1;
+int upstream_deleted_2 = 2;
diff --git a/src/upstream_added.cc b/src/upstream_added.cc
deleted file mode 100644
index 3333333..0000000
--- a/src/upstream_added.cc
+++ /dev/null
@@ -1,4 +0,0 @@
-int only_in_rebased = 1;
diff --git a/src/upstream_deleted.cc b/src/upstream_deleted.cc
new file mode 100644
index 0000000..4444444
--- /dev/null
+++ b/src/upstream_deleted.cc
@@ -0,0 +1,3 @@
+int only_in_unrebased = 1;
diff --git a/src/untracked_upstream.cc b/src/untracked_upstream.cc
index 5555555..6666666 100644
--- a/src/untracked_upstream.cc
+++ b/src/untracked_upstream.cc
@@ -1,2 +1,3 @@
-int a = 1;
--- a/src/test.cc
+++ /dev/null
@@ -99,1 +99,1 @@
+int a = 2;
diff --git a/src/hunk_past_maxline.cc b/src/hunk_past_maxline.cc
index 6666666..7777777 100644
--- a/src/hunk_past_maxline.cc
+++ b/src/hunk_past_maxline.cc
@@ -1,3 +1,3 @@
-a
-b
-c
+x
+y
+z
@@ -50,1 +50,1 @@
-old50
+new50
diff --git a/src/untracked_added.cc b/src/untracked_added.cc
deleted file mode 100644
index 7777777..0000000
--- a/src/untracked_added.cc
+++ /dev/null
@@ -1,2 +0,0 @@
-int b = 1;
`
	mapping, err := ParseGitDiffMapping(diff, map[string]int{
		"src/test.cc":              15,
		"src/upstream_added.cc":    4,
		"src/hunk_past_maxline.cc": 3,
	})
	if err != nil {
		t.Fatalf("ParseGitDiffMapping() unexpected error: %s", err)
	}
	if _, bogus := mapping["src/should_be_ignored.cc"]; bogus {
		t.Errorf("ParseGitDiffMapping() included bogus file from +++ line inside hunk body")
	}
	if _, deleted := mapping["src/upstream_deleted.cc"]; deleted {
		t.Errorf("ParseGitDiffMapping() included upstream-deleted file src/upstream_deleted.cc")
	}
	if _, untracked := mapping["src/untracked_upstream.cc"]; untracked {
		t.Errorf("ParseGitDiffMapping() included file absent from maxLines: src/untracked_upstream.cc")
	}
	if _, untrackedAdded := mapping["src/untracked_added.cc"]; untrackedAdded {
		t.Errorf("ParseGitDiffMapping() included upstream-added file absent from maxLines: src/untracked_added.cc")
	}
	addedMap, ok := mapping["src/upstream_added.cc"]
	if !ok || len(addedMap) != 0 {
		t.Errorf("ParseGitDiffMapping()[\"src/upstream_added.cc\"] = %v (ok=%v), want empty LineMapping", addedMap, ok)
	}
	pastMaxMap, ok := mapping["src/hunk_past_maxline.cc"]
	if !ok || len(pastMaxMap) != 0 {
		t.Errorf("ParseGitDiffMapping()[\"src/hunk_past_maxline.cc\"] = %v (ok=%v), want empty LineMapping bounded at maxLine=3", pastMaxMap, ok)
	}

	wantFileMap := LineMapping{
		1:  1,
		2:  2,
		6:  3,
		7:  4,
		8:  5,
		9:  6,
		11: 9,
		12: 10,
		13: 13,
		14: 14,
		15: 15,
	}
	fileMap, ok := mapping["src/test.cc"]
	if !ok {
		t.Fatalf("ParseGitDiffMapping() missing mapping for src/test.cc")
	}
	if !reflect.DeepEqual(fileMap, wantFileMap) {
		t.Errorf("ParseGitDiffMapping()[\"src/test.cc\"] = %v, want %v", fileMap, wantFileMap)
	}

	// Verify rebaseData handles non-empty blockData without panicking on nil map assignment.
	ld, bd := rebaseData(
		lineData{{line: 6, count: 2}},
		blockData{6: {{first: 13, last: -1}}},
		fileMap,
	)
	wantLD := lineData{{line: 3, count: 2}}
	if !reflect.DeepEqual(ld, wantLD) {
		t.Errorf("rebaseData() lineData = %+v, want %+v", ld, wantLD)
	}
	wantBD := blockData{3: {{first: 13, last: -1}}}
	if !reflect.DeepEqual(bd, wantBD) {
		t.Errorf("rebaseData() blockData = %+v, want %+v", bd, wantBD)
	}
}

func runGitForTest(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(),
		"GIT_CONFIG_GLOBAL=/dev/null",
		"GIT_CONFIG_SYSTEM=/dev/null",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_AUTHOR_NAME=Test",
		"GIT_AUTHOR_EMAIL=test@example.com",
		"GIT_COMMITTER_NAME=Test",
		"GIT_COMMITTER_EMAIL=test@example.com",
	)
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v failed: %s\n%s", args, err, out)
	}
	return strings.TrimSpace(string(out))
}

func TestComputeGitDiffMappingStubGit(t *testing.T) {
	baseDir := t.TempDir()
	repoDir := filepath.Join(baseDir, "subrepo")
	if err := os.MkdirAll(repoDir, 0o755); err != nil {
		t.Fatal(err)
	}

	binDir := t.TempDir()
	argsFile := filepath.Join(binDir, "git_args.txt")
	stubScript := fmt.Sprintf(`#!/bin/sh
printf '%%s\n' "$@" > %q
cat <<'EOF'
diff --git a/src/a.cc b/src/a.cc
index 1111111..2222222 100644
--- a/src/a.cc
+++ b/src/a.cc
@@ -1,2 +0,0 @@
-// up1
-// up2
diff --git a/src/new.cc b/src/new.cc
deleted file mode 100644
--- a/src/new.cc
+++ /dev/null
@@ -1 +0,0 @@
-int upstream_only();
EOF
`, argsFile)
	if err := os.WriteFile(filepath.Join(binDir, "git"), []byte(stubScript), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", binDir+string(os.PathListSeparator)+os.Getenv("PATH"))

	maxLines := map[string]int{
		"subrepo/src/a.cc":   6,
		"subrepo/src/new.cc": 1,
		"other/src/b.cc":     10,
	}
	got, err := ComputeGitDiffMapping(baseDir, repoDir, "rebased_sha", "unrebased_sha", maxLines)
	if err != nil {
		t.Fatalf("ComputeGitDiffMapping() unexpected error: %s", err)
	}
	want := &DiffMapping{
		"subrepo/src/a.cc":   {3: 1, 4: 2, 5: 3, 6: 4},
		"subrepo/src/new.cc": {},
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("ComputeGitDiffMapping() = %#v, want %#v", got, want)
	}

	rawArgs, err := os.ReadFile(argsFile)
	if err != nil {
		t.Fatalf("reading captured git args: %s", err)
	}
	gotArgs := strings.Split(strings.TrimSpace(string(rawArgs)), "\n")
	wantArgs := []string{
		"-c",
		"core.quotePath=false",
		"diff",
		"--no-ext-diff",
		"--no-renames",
		"--no-color",
		"--src-prefix=a/",
		"--dst-prefix=b/",
		"--relative",
		"--unified=0",
		"rebased_sha",
		"unrebased_sha",
		"--",
	}
	if !reflect.DeepEqual(gotArgs, wantArgs) {
		t.Errorf("git args = %q, want %q", gotArgs, wantArgs)
	}

	// Verify out-of-tree diffRepo is rejected.
	outsideDir := t.TempDir()
	if _, err := ComputeGitDiffMapping(baseDir, outsideDir, "rebased_sha", "unrebased_sha", maxLines); err == nil {
		t.Errorf("ComputeGitDiffMapping() with out-of-tree repoDir succeeded, want error")
	}
}

func TestComputeGitDiffMapping(t *testing.T) {
	if _, err := exec.LookPath("git"); err != nil {
		t.Skip("git binary not found in PATH")
	}

	baseDir := t.TempDir()
	// Create a nested repository inside baseDir to exercise -diff-repo prefixing.
	repoDir := filepath.Join(baseDir, "subrepo")
	if err := os.MkdirAll(filepath.Join(repoDir, "src"), 0o755); err != nil {
		t.Fatal(err)
	}

	runGitForTest(t, repoDir, "init")
	writeFile := func(rel, content string) {
		t.Helper()
		full := filepath.Join(repoDir, rel)
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	// Base commit.
	writeFile("src/a.cc", "int line1();\nint line2();\nint line3();\n")
	runGitForTest(t, repoDir, "add", ".")
	runGitForTest(t, repoDir, "commit", "-m", "base")
	baseRev := runGitForTest(t, repoDir, "rev-parse", "HEAD")

	// Un-rebased CL commit on baseRev (adds CL line at line 4).
	runGitForTest(t, repoDir, "checkout", "-b", "cl-unrebased", baseRev)
	writeFile("src/a.cc", "int line1();\nint line2();\nint line3();\nint cl_fn() { return 1; }\n")
	runGitForTest(t, repoDir, "add", ".")
	runGitForTest(t, repoDir, "commit", "-m", "cl on base")
	unrebasedRev := runGitForTest(t, repoDir, "rev-parse", "HEAD")

	// Upstream advances by inserting 2 lines at top of src/a.cc and adding src/new.cc.
	runGitForTest(t, repoDir, "checkout", "-b", "upstream", baseRev)
	writeFile("src/a.cc", "// up1\n// up2\nint line1();\nint line2();\nint line3();\n")
	writeFile("src/new.cc", "int upstream_only();\n")
	runGitForTest(t, repoDir, "add", ".")
	runGitForTest(t, repoDir, "commit", "-m", "upstream change")
	upstreamRev := runGitForTest(t, repoDir, "rev-parse", "HEAD")

	// Rebased CL commit on upstreamRev (CL line is now line 6).
	runGitForTest(t, repoDir, "checkout", "-b", "cl-rebased", upstreamRev)
	writeFile("src/a.cc", "// up1\n// up2\nint line1();\nint line2();\nint line3();\nint cl_fn() { return 1; }\n")
	runGitForTest(t, repoDir, "add", ".")
	runGitForTest(t, repoDir, "commit", "-m", "cl rebased")
	rebasedRev := runGitForTest(t, repoDir, "rev-parse", "HEAD")

	// Advance HEAD beyond rebasedRev to verify explicit rebasedRev is used instead of HEAD.
	writeFile("src/a.cc", "// later1\n// later2\n// later3\n// up1\n// up2\nint line1();\nint line2();\nint line3();\nint cl_fn() { return 1; }\n")
	runGitForTest(t, repoDir, "add", ".")
	runGitForTest(t, repoDir, "commit", "-m", "head moved ahead")

	maxLines := map[string]int{
		"subrepo/src/a.cc":   6,
		"subrepo/src/new.cc": 1,
		"other/src/b.cc":     10,
	}
	got, err := ComputeGitDiffMapping(baseDir, repoDir, rebasedRev, unrebasedRev, maxLines)
	if err != nil {
		t.Fatalf("ComputeGitDiffMapping() unexpected error: %s", err)
	}
	want := &DiffMapping{
		"subrepo/src/a.cc": {
			3: 1,
			4: 2,
			5: 3,
			6: 4,
		},
		"subrepo/src/new.cc": {},
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("ComputeGitDiffMapping() = %#v, want %#v", got, want)
	}

	// Verify out-of-tree diffRepo is rejected.
	outsideDir := t.TempDir()
	if _, err := ComputeGitDiffMapping(baseDir, outsideDir, rebasedRev, unrebasedRev, maxLines); err == nil {
		t.Errorf("ComputeGitDiffMapping() with out-of-tree repoDir succeeded, want error")
	}
}

func TestRemapSegmentsEquivalence(t *testing.T) {
	tests := []struct {
		name     string
		segments []llvm.Segment
		mapping  LineMapping
	}{
		{
			name: "pure shift down",
			segments: []llvm.Segment{
				{LineNumber: 5, ColumnNumber: 1, Count: 10, HasCount: true, IsRegionEntry: true},
				{LineNumber: 8, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{5: 2, 6: 3, 7: 4, 8: 5},
		},
		{
			name: "opening segment on unmapped upstream line",
			segments: []llvm.Segment{
				{LineNumber: 3, ColumnNumber: 1, Count: 7, HasCount: true, IsRegionEntry: true},
				{LineNumber: 7, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{4: 2, 5: 3, 6: 4, 7: 5},
		},
		{
			name: "closing segment on unmapped upstream line does not leak",
			segments: []llvm.Segment{
				{LineNumber: 2, ColumnNumber: 1, Count: 9, HasCount: true, IsRegionEntry: true},
				{LineNumber: 5, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
				{LineNumber: 7, ColumnNumber: 1, Count: 3, HasCount: true, IsRegionEntry: true},
				{LineNumber: 9, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{2: 2, 3: 3, 4: 4, 6: 5, 7: 6, 8: 7, 9: 8},
		},
		{
			name: "adjacent function starts immediately after unmapped closing line",
			segments: []llvm.Segment{
				{LineNumber: 2, ColumnNumber: 1, Count: 100, HasCount: true, IsRegionEntry: true},
				{LineNumber: 4, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
				{LineNumber: 5, ColumnNumber: 10, Count: 3, HasCount: true, IsRegionEntry: true},
				{LineNumber: 7, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{2: 2, 3: 3, 5: 4, 6: 5, 7: 6},
		},
		{
			name: "gap of unmapped target lines inside active covered region",
			segments: []llvm.Segment{
				{LineNumber: 2, ColumnNumber: 1, Count: 5, HasCount: true, IsRegionEntry: true},
				{LineNumber: 6, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{2: 2, 3: 3, 4: 7, 5: 8, 6: 9},
		},
		{
			name: "uncovered region carried across unmapped line into partially covered line",
			segments: []llvm.Segment{
				{LineNumber: 2, ColumnNumber: 1, Count: 0, HasCount: true, IsRegionEntry: true},
				{LineNumber: 4, ColumnNumber: 10, Count: 4, HasCount: true, IsRegionEntry: true},
				{LineNumber: 4, ColumnNumber: 20, Count: 0, HasCount: true, IsRegionEntry: false},
				{LineNumber: 5, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{1: 1, 4: 2, 5: 3},
		},
		{
			name: "final mapped line inherits count with closing segment unmapped",
			segments: []llvm.Segment{
				{LineNumber: 2, ColumnNumber: 1, Count: 12, HasCount: true, IsRegionEntry: true},
				{LineNumber: 5, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{2: 1, 3: 2, 4: 3},
		},
		{
			name: "final mapped line with own segment and unmapped closing segment does not leak to EOF",
			segments: []llvm.Segment{
				{LineNumber: 2, ColumnNumber: 1, Count: 5, HasCount: true, IsRegionEntry: true},
				{LineNumber: 2, ColumnNumber: 10, Count: 0, HasCount: true, IsRegionEntry: true},
				{LineNumber: 3, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{2: 2},
		},
		{
			name: "partially covered line ending in uncovered region followed by unmapped close and new region",
			segments: []llvm.Segment{
				{LineNumber: 2, ColumnNumber: 1, Count: 5, HasCount: true, IsRegionEntry: true},
				{LineNumber: 2, ColumnNumber: 10, Count: 0, HasCount: true, IsRegionEntry: true},
				{LineNumber: 3, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
				{LineNumber: 4, ColumnNumber: 1, Count: 8, HasCount: true, IsRegionEntry: true},
				{LineNumber: 5, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{2: 2, 4: 3, 5: 4},
		},
		{
			name: "partially covered line ending in uncovered region followed by unmapped close and indented region",
			segments: []llvm.Segment{
				{LineNumber: 2, ColumnNumber: 1, Count: 5, HasCount: true, IsRegionEntry: true},
				{LineNumber: 2, ColumnNumber: 10, Count: 0, HasCount: true, IsRegionEntry: true},
				{LineNumber: 3, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
				{LineNumber: 4, ColumnNumber: 10, Count: 8, HasCount: true, IsRegionEntry: true},
				{LineNumber: 5, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{2: 2, 4: 3, 5: 4},
		},
		{
			name: "partially covered line ending in uncovered region followed by unmapped outer count restore",
			segments: []llvm.Segment{
				{LineNumber: 1, ColumnNumber: 1, Count: 5, HasCount: true, IsRegionEntry: true},
				{LineNumber: 2, ColumnNumber: 10, Count: 0, HasCount: true, IsRegionEntry: true},
				{LineNumber: 3, ColumnNumber: 4, Count: 5, HasCount: true, IsRegionEntry: false},
				{LineNumber: 5, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{1: 1, 2: 2, 4: 3, 5: 4},
		},
		{
			name: "skipped region following active region across unmapped line",
			segments: []llvm.Segment{
				{LineNumber: 2, ColumnNumber: 1, Count: 8, HasCount: true, IsRegionEntry: true},
				{LineNumber: 4, ColumnNumber: 1, Count: 0, HasCount: false, IsRegionEntry: true},
				{LineNumber: 6, ColumnNumber: 1, Count: 2, HasCount: true, IsRegionEntry: true},
				{LineNumber: 7, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
			},
			mapping: LineMapping{2: 2, 4: 3, 5: 4, 6: 5, 7: 6},
		},
		{
			name: "empty mapping drops all segments",
			segments: []llvm.Segment{
				{LineNumber: 1, ColumnNumber: 1, Count: 1, HasCount: true, IsRegionEntry: true},
			},
			mapping: LineMapping{},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			origLD, origBD := extractData(tc.segments)
			wantLD, wantBD := rebaseData(origLD, origBD, tc.mapping)

			remapped := RemapSegments(tc.segments, tc.mapping)
			if remapped == nil {
				t.Fatalf("RemapSegments() returned nil slice, want non-nil")
			}
			for i := 1; i < len(remapped); i++ {
				prev, cur := remapped[i-1], remapped[i]
				if cur.LineNumber < prev.LineNumber || (cur.LineNumber == prev.LineNumber && cur.ColumnNumber < prev.ColumnNumber) {
					t.Errorf("RemapSegments() not sorted at index %d: %+v after %+v", i, cur, prev)
				}
			}
			if len(tc.segments) > 0 && !tc.segments[len(tc.segments)-1].HasCount && len(remapped) > 0 {
				if remapped[len(remapped)-1].HasCount {
					t.Errorf("RemapSegments() left active trailing segment when original ended closed: %+v", remapped)
				}
			}

			gotLD, gotBD := extractData(remapped)
			if !reflect.DeepEqual(gotLD, wantLD) {
				t.Errorf("extractData(RemapSegments()) lineData = %+v, want %+v (remapped=%+v)", gotLD, wantLD, remapped)
			}
			if !reflect.DeepEqual(gotBD, wantBD) {
				t.Errorf("extractData(RemapSegments()) blockData = %+v, want %+v (remapped=%+v)", gotBD, wantBD, remapped)
			}
		})
	}
}

func TestRemapExportAndJSONRoundTrip(t *testing.T) {
	export := &llvm.Export{
		Type:    "llvm.coverage.json.export",
		Version: "2.0.1",
		Data: []llvm.Data{
			{
				Files: []llvm.File{
					{
						Filename: "/repo/src/test.cc",
						Segments: []llvm.Segment{
							{LineNumber: 5, ColumnNumber: 1, Count: 3, HasCount: true, IsRegionEntry: true},
							{LineNumber: 7, ColumnNumber: 2, Count: 0, HasCount: false, IsRegionEntry: false},
						},
					},
					{
						Filename: "/repo/src/upstream_added.cc",
						Segments: []llvm.Segment{
							{LineNumber: 1, ColumnNumber: 1, Count: 1, HasCount: true, IsRegionEntry: true},
						},
					},
					{
						Filename: "/repo/src/untouched.cc",
						Segments: []llvm.Segment{
							{LineNumber: 2, ColumnNumber: 1, Count: 5, HasCount: true, IsRegionEntry: true},
						},
					},
				},
				Functions: []llvm.Function{
					{
						Name:      "foo",
						Count:     3,
						Filenames: []string{"/repo/src/test.cc"},
						Regions: []llvm.Region{
							{LineStart: 5, ColumnStart: 1, LineEnd: 7, ColumnEnd: 2, ExecutionCount: 3},
						},
					},
					{
						Name:      "upstream_only",
						Count:     1,
						Filenames: []string{"/repo/src/upstream_added.cc"},
						Regions: []llvm.Region{
							{LineStart: 1, ColumnStart: 1, LineEnd: 2, ColumnEnd: 2, ExecutionCount: 1},
						},
					},
				},
			},
		},
	}

	mapping := DiffMapping{
		"src/test.cc":           {5: 2, 6: 3, 7: 4},
		"src/upstream_added.cc": {},
	}
	if err := RemapExport(export, "/repo", mapping); err != nil {
		t.Fatalf("RemapExport() unexpected error: %s", err)
	}
	if len(export.Data[0].Files) != 2 {
		t.Fatalf("len(Files) = %d, want 2 (upstream_added.cc should be omitted)", len(export.Data[0].Files))
	}
	if len(export.Data[0].Functions) != 1 {
		t.Fatalf("len(Functions) = %d, want 1 (upstream_only should be omitted)", len(export.Data[0].Functions))
	}

	data, err := json.Marshal(export)
	if err != nil {
		t.Fatalf("json.Marshal(export) failed: %s", err)
	}
	// Verify Segment marshals as a 6-element JSON array rather than a struct object.
	if strings.Contains(string(data), "LineNumber") {
		t.Errorf("marshaled LLVM export encoded Segment as JSON object instead of array: %s", string(data))
	}

	var roundTripped llvm.Export
	if err := json.Unmarshal(data, &roundTripped); err != nil {
		t.Fatalf("json.Unmarshal(roundTripped) failed: %s", err)
	}
	if !reflect.DeepEqual(&roundTripped, export) {
		t.Errorf("JSON round-trip mismatch:\ngot:  %+v\nwant: %+v", &roundTripped, export)
	}
	if gotLine := roundTripped.Data[0].Files[0].Segments[0].LineNumber; gotLine != 2 {
		t.Errorf("remapped src/test.cc first segment line = %d, want 2", gotLine)
	}
	if gotLine := roundTripped.Data[0].Files[1].Segments[0].LineNumber; gotLine != 2 {
		t.Errorf("untouched src/untouched.cc first segment line = %d, want 2", gotLine)
	}
	gotRegion := roundTripped.Data[0].Functions[0].Regions[0]
	if gotRegion.LineStart != 2 || gotRegion.LineEnd != 4 {
		t.Errorf("remapped function foo region lines = %d..%d, want 2..4", gotRegion.LineStart, gotRegion.LineEnd)
	}
}

func TestExtractMaxLines(t *testing.T) {
	export := &llvm.Export{
		Data: []llvm.Data{
			{
				Files: []llvm.File{
					{
						Filename: "/repo/src/foo.cc",
						Segments: []llvm.Segment{{LineNumber: 10}, {LineNumber: 42}},
					},
					{
						Filename: "/outside/bar.cc",
						Segments: []llvm.Segment{{LineNumber: 99}},
					},
				},
				Functions: []llvm.Function{
					{
						Name:      "foo_fn",
						Filenames: []string{"/repo/src/foo.cc"},
						Regions:   []llvm.Region{{LineStart: 10, LineEnd: 50, FileID: 0}},
					},
				},
			},
		},
	}
	got := ExtractMaxLines(export, "/repo")
	want := map[string]int{"src/foo.cc": 50}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("ExtractMaxLines() = %v, want %v", got, want)
	}
}
