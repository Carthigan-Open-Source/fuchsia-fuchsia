// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// gn2gone finds directories whose bazel2gn-synced GN targets are no longer
// used by GN, explains what still uses the others, and unsyncs ready ones.
package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"sort"
	"strings"

	"go.fuchsia.dev/fuchsia/build/tools/gn2gone"
)

const usage = `Usage: gn2gone [flags] <command> [args]

Commands:
  scan [--follow=false] [--rank]
                       Report every bazel2gn sentinel directory: READY,
                       EMPTY_SENTINEL, BLOCKED_DUAL_TESTED,
                       BLOCKED_TESTS_UNWIRED, BLOCKED_BY_DEAD_GN, or BLOCKED.
                       By default, follows blockers transitively to mark
                       directories blocked only by dead hand-written GN code
                       (BLOCKED_BY_DEAD_GN) and list glue that BUILD.bazel
                       already defines (pass --follow=false to disable). --rank
                       lists the root blockers of live BLOCKED directories.
  query <label>        List GN references to synced targets: //dir, //dir:*,
                       or //dir:target, annotating blockers from dead GN code.
  empty-groups         Report hand-written empty GN test groups and their
                       callers across the checkout.
  unsync [--waves | --dry-run] [<dir>...]
                       Unsync READY directories (all of them by default;
                       with --waves, repeat until none remain): delete BUILD.gn
                       or strip the sentinel and everything below it, remove
                       test group entries, and strip @bazel2gn: annotations and
                       GN-only attributes from BUILD.bazel. Edits the working
                       tree only; nothing is committed. --dry-run prints the
                       edits without making them.

Flags:
`

func main() {
	fs := flag.NewFlagSet("gn2gone", flag.ExitOnError)
	fuchsiaDir := fs.String("fuchsia_dir", os.Getenv("FUCHSIA_DIR"), "Fuchsia root directory. Defaults to $FUCHSIA_DIR.")
	gnBin := fs.String("gn_bin", "", "Path to gn. Defaults to the prebuilt under --fuchsia_dir.")
	jsonOut := fs.Bool("json", false, "Print JSON instead of text.")
	verbose := fs.Bool("v", false, "scan: also list blockers of BLOCKED directories.")
	waves := fs.Bool("waves", false, "unsync: repeat scan and unsync until no READY directories remain.")
	dryRun := fs.Bool("dry-run", false, "unsync: print the planned edits and touched files without changing anything.")
	outFile := fs.String("o", "", "Write the report to this file instead of stdout.")
	follow := fs.Bool("follow", true, "scan: follow blockers through dead hand-written GN code (BLOCKED_BY_DEAD_GN) and report glue already in BUILD.bazel (pass --follow=false to disable).")
	rank := fs.Bool("rank", false, "scan: rank the root blockers of BLOCKED directories.")
	workers := fs.Int("workers", runtime.NumCPU(), "Number of gn processes to run in parallel.")
	batch := fs.Int("batch", 50, "Number of files per gn process.")
	fs.Usage = func() {
		fmt.Fprint(fs.Output(), usage)
		fs.PrintDefaults()
	}
	// Accept flags anywhere: `gn2gone --json scan`, `gn2gone scan --json`,
	// `gn2gone query //foo --json`.
	var positional []string
	argv := os.Args[1:]
	for {
		fs.Parse(argv)
		if fs.NArg() == 0 {
			break
		}
		positional = append(positional, fs.Arg(0))
		argv = fs.Args()[1:]
	}
	cmd, args := "", []string(nil)
	if len(positional) > 0 {
		cmd, args = positional[0], positional[1:]
	}
	switch cmd {
	case "scan":
	case "query":
		if len(args) != 1 {
			fatalf("query takes exactly one label")
		}
	case "empty-groups":
		if len(args) != 0 {
			fatalf("empty-groups takes no arguments")
		}
	case "unsync":
		if *waves && len(args) > 0 {
			fatalf("--waves cannot be combined with explicit directories")
		}
		if *waves && *dryRun {
			fatalf("--dry-run cannot be combined with --waves: each wave is planned from the previous wave's edits")
		}
	default:
		fs.Usage()
		os.Exit(2)
	}
	if *fuchsiaDir == "" {
		fatalf("--fuchsia_dir is required (or set $FUCHSIA_DIR)")
	}
	root, err := filepath.Abs(*fuchsiaDir)
	if err != nil {
		fatalf("%v", err)
	}
	if *gnBin == "" {
		*gnBin = filepath.Join(root, "prebuilt", "third_party", "gn", hostTag(), "gn")
	}

	ctx := context.Background()
	loadOpts := gn2gone.LoadOptions{Root: root, GNBin: *gnBin, BatchSize: *batch, Workers: *workers}
	idx, stats, err := gn2gone.Load(ctx, loadOpts)
	if err != nil {
		fatalf("%v", err)
	}
	// A file that failed to parse may hold references to synced targets, so
	// results are incomplete: report it, exit non-zero, and never unsync.
	for _, e := range stats.ParseErrors {
		fmt.Fprintf(os.Stderr, "error: %v\n", e)
	}
	incomplete := len(stats.ParseErrors) > 0
	if incomplete && cmd == "unsync" {
		fatalf("refusing to unsync: %d GN files failed to parse, so their references are unknown", len(stats.ParseErrors))
	}
	defer func() {
		if incomplete {
			fatalf("results are incomplete: %d GN files failed to parse", len(stats.ParseErrors))
		}
	}()

	var out io.Writer = os.Stdout
	if *outFile != "" {
		f, err := os.Create(*outFile)
		if err != nil {
			fatalf("%v", err)
		}
		defer func() {
			if err := f.Close(); err != nil {
				fatalf("%v", err)
			}
		}()
		out = f
	}

	switch cmd {
	case "scan":
		reps := idx.ScanAll()
		var roots []gn2gone.RootBlocker
		if *follow || *rank {
			roots = idx.Follow(reps, *follow, *rank)
		}
		if *jsonOut {
			res := scanJSON{Reports: reps, ParseErrors: []string{}, Unattributed: []string{}, RootBlockers: roots}
			for _, e := range stats.ParseErrors {
				res.ParseErrors = append(res.ParseErrors, e.Error())
			}
			for _, l := range stats.Unattributed {
				res.Unattributed = append(res.Unattributed, fmt.Sprintf("%s:%d %q", l.File, l.Line, l.Value))
			}
			writeJSON(out, res)
			return
		}
		printScan(out, reps, stats, *verbose)
		if *follow {
			printGlue(out, reps)
		}
		if *rank {
			printRank(out, roots)
		}
	case "query":
		refs, err := idx.Query(args[0])
		if err != nil {
			fatalf("%v", err)
		}
		if *jsonOut {
			writeJSON(out, refs)
			return
		}
		if len(refs) == 0 {
			fmt.Fprintf(out, "No GN references to synced targets of %s.\n", args[0])
		}
		for _, r := range refs {
			fmt.Fprintln(out, r.String())
		}
	case "empty-groups":
		groups := idx.EmptyGroups()
		if *jsonOut {
			res := emptyGroupsJSON{EmptyGroups: groups, ParseErrors: []string{}}
			if res.EmptyGroups == nil {
				res.EmptyGroups = []*gn2gone.EmptyGroup{}
			}
			for _, e := range stats.ParseErrors {
				res.ParseErrors = append(res.ParseErrors, e.Error())
			}
			writeJSON(out, res)
			return
		}
		printEmptyGroups(out, groups, stats)
	case "unsync":
		if n := len(stats.Unattributed); n > 0 {
			fmt.Fprintf(os.Stderr, "note: %d dynamic strings may name sentinel directories but block none; review them with `gn2gone scan -v` before landing.\n", n)
		}
		var plan *gn2gone.Plan
		waveCount := 1
		if *waves {
			var err error
			plan, waveCount, err = gn2gone.UnsyncWaves(ctx, idx, loadOpts)
			if err != nil {
				fatalf("%v", err)
			}
			if len(plan.Dirs) == 0 {
				fmt.Fprintln(out, "Nothing to unsync.")
				return
			}
		} else {
			var reps []*gn2gone.DirReport
			// ScanAll, not Scan: only it finds cycle units.
			all := idx.ScanAll()
			if len(args) == 0 {
				for _, r := range all {
					if r.State == gn2gone.StateReady {
						reps = append(reps, r)
					}
				}
			} else {
				byDir := map[string]*gn2gone.DirReport{}
				for _, r := range all {
					byDir[r.Dir] = r
				}
				for _, a := range args {
					d := strings.TrimSuffix(strings.TrimPrefix(a, "//"), "/")
					if !idx.Resolver.IsSentinelDir(d) {
						fatalf("//%s has no BUILD.gn with the bazel2gn sentinel", d)
					}
					reps = append(reps, byDir[d])
				}
			}
			plan = idx.PlanUnsync(reps)
			for _, d := range sortedKeys(plan.Skipped) {
				fmt.Fprintf(os.Stderr, "skipping //%s: %s (run `gn2gone query //%s` for details)\n", d, plan.Skipped[d], d)
			}
			if len(plan.Dirs) == 0 {
				fmt.Fprintln(out, "Nothing to unsync.")
				return
			}
			if !*dryRun {
				if err := plan.Apply(ctx, root, *gnBin); err != nil {
					fatalf("%v", err)
				}
			}
		}
		switch {
		case *dryRun:
			fmt.Fprintf(out, "Would unsync %d directories (dry run; nothing changed):\n", len(plan.Dirs))
		case waveCount > 1:
			fmt.Fprintf(out, "Unsynced %d directories across %d waves:\n", len(plan.Dirs), waveCount)
		default:
			fmt.Fprintf(out, "Unsynced %d directories:\n", len(plan.Dirs))
		}
		for _, d := range plan.Dirs {
			fmt.Fprintf(out, "  //%s\n", d)
		}
		if *dryRun {
			fmt.Fprintln(out, "\nEdits:")
			for _, e := range plan.EditLines() {
				fmt.Fprintf(out, "  %s\n", e)
			}
		}
		printFilesByRepo(out, root, plan.Files())
		if len(plan.FollowUps) > 0 {
			fmt.Fprintln(out, "\nFollow-ups (not edited; review them before landing; line numbers are from before the edit):")
			for _, f := range plan.FollowUps {
				fmt.Fprintf(out, "  %s\n", f)
			}
		}
	}
}

// scanJSON is the `scan --json` output.
type scanJSON struct {
	Reports []*gn2gone.DirReport `json:"reports"`
	// ParseErrors lists GN files that failed to parse. If non-empty, the
	// reports are incomplete.
	ParseErrors []string `json:"parse_errors"`
	// Unattributed lists dynamic strings ("file:line literal") that may name
	// sentinel directories but block none, because their static prefix is
	// empty or too broad.
	Unattributed []string `json:"unattributed_dynamic_labels"`
	// RootBlockers (--rank) ranks the root blockers of live BLOCKED
	// directories.
	RootBlockers []gn2gone.RootBlocker `json:"root_blockers,omitempty"`
}

// emptyGroupsJSON is the `empty-groups --json` output.
type emptyGroupsJSON struct {
	EmptyGroups []*gn2gone.EmptyGroup `json:"empty_groups"`
	// ParseErrors lists GN files that failed to parse. If non-empty, the
	// results are incomplete.
	ParseErrors []string `json:"parse_errors"`
}

func hostTag() string {
	arch := runtime.GOARCH
	if arch == "amd64" {
		arch = "x64"
	}
	osName := runtime.GOOS
	if osName == "darwin" {
		osName = "mac"
	}
	return osName + "-" + arch
}

func printScan(w io.Writer, reps []*gn2gone.DirReport, stats *gn2gone.Stats, verbose bool) {
	counts := map[gn2gone.State]int{}
	for _, r := range reps {
		counts[r.State]++
	}
	fmt.Fprintf(w, "Scanned %d GN files (%d string literals) in %.1fs (parsing %.1fs).\n",
		stats.Files, stats.Literals, stats.TotalTime.Seconds(), stats.ParseTime.Seconds())
	dead := ""
	if n := counts[gn2gone.StateBlockedByDeadGN]; n > 0 {
		dead = fmt.Sprintf(", %d BLOCKED_BY_DEAD_GN", n)
	}
	fmt.Fprintf(w, "%d sentinel directories: %d READY, %d BLOCKED_DUAL_TESTED, %d BLOCKED_TESTS_UNWIRED, %d EMPTY_SENTINEL%s, %d BLOCKED.\n",
		len(reps), counts[gn2gone.StateReady], counts[gn2gone.StateBlockedDualTested], counts[gn2gone.StateBlockedTestsUnwired],
		counts[gn2gone.StateEmptySentinel], dead, counts[gn2gone.StateBlocked])
	fmt.Fprintf(w, "%d dynamic strings may name sentinel directories but block none (static prefix empty or matching more than 50); -v lists them.\n\n",
		len(stats.Unattributed))
	if verbose && len(stats.Unattributed) > 0 {
		fmt.Fprintln(w, "Unattributed dynamic strings:")
		for _, l := range stats.Unattributed {
			fmt.Fprintf(w, "  %s:%d %q\n", l.File, l.Line, l.Value)
		}
		fmt.Fprintln(w)
	}
	for _, st := range []gn2gone.State{gn2gone.StateReady, gn2gone.StateBlockedDualTested, gn2gone.StateBlockedTestsUnwired, gn2gone.StateEmptySentinel, gn2gone.StateBlockedByDeadGN} {
		if counts[st] == 0 {
			continue
		}
		fmt.Fprintf(w, "%s:\n", st)
		for _, r := range reps {
			if r.State != st {
				continue
			}
			switch st {
			case gn2gone.StateReady:
				unit := ""
				if len(r.Unit) > 0 {
					unit = ", cycle unit with //" + strings.Join(r.Unit, ", //")
				}
				fmt.Fprintf(w, "  //%s  (%s, %d cleanup entries%s)\n", r.Dir, r.Mode, len(r.Cleanup), unit)
			case gn2gone.StateBlockedByDeadGN:
				var dead []string
				for _, d := range r.DeadGN {
					dead = append(dead, d.String())
				}
				line := fmt.Sprintf("  //%s  [%s]", r.Dir, r.Confidence)
				if len(dead) > 0 {
					line += " dead: " + strings.Join(dead, ", ")
				}
				if len(r.DeadVia) > 0 {
					line += " via " + strings.Join(r.DeadVia, ", ")
				}
				fmt.Fprintln(w, line)
			case gn2gone.StateBlockedDualTested:
				fmt.Fprintf(w, "  //%s  tests GN-built: %s\n", r.Dir, strings.Join(r.UnderTest, ", "))
			case gn2gone.StateBlockedTestsUnwired:
				fmt.Fprintf(w, "  //%s  unwired: %s\n", r.Dir, strings.Join(r.UnwiredTests, ", "))
			default:
				fmt.Fprintf(w, "  //%s\n", r.Dir)
			}
		}
		fmt.Fprintln(w)
	}
	// Blocked directories, fewest blockers first: the closest to READY.
	var blocked []*gn2gone.DirReport
	for _, r := range reps {
		if r.State == gn2gone.StateBlocked {
			blocked = append(blocked, r)
		}
	}
	sort.SliceStable(blocked, func(i, j int) bool {
		return referencingTargets(blocked[i]) < referencingTargets(blocked[j])
	})
	if len(blocked) > 0 {
		fmt.Fprintf(w, "BLOCKED (fewest referencing targets first):\n")
	}
	for _, r := range blocked {
		fmt.Fprintf(w, "  //%s  %d referencing targets\n", r.Dir, referencingTargets(r))
		if verbose {
			for _, b := range r.Blockers {
				fmt.Fprintf(w, "      %s\n", b.String())
			}
		}
	}
}

func printGlue(w io.Writer, reps []*gn2gone.DirReport) {
	var glued []*gn2gone.DirReport
	for _, r := range reps {
		if len(r.GlueInBazel) > 0 {
			glued = append(glued, r)
		}
	}
	if len(glued) == 0 {
		return
	}
	fmt.Fprintf(w, "\nBlocked only by their own glue, which BUILD.bazel already defines (%d directories; repoint the consumers):\n", len(glued))
	for _, r := range glued {
		fmt.Fprintf(w, "  //%s\n", r.Dir)
		for _, g := range r.GlueInBazel {
			fmt.Fprintf(w, "      :%s (%s)\n", g.Name, g.Template)
			for _, c := range g.Consumers {
				fmt.Fprintf(w, "          <- %s\n", c)
			}
		}
	}
}

// printRank prints the top root blockers.
func printRank(w io.Writer, roots []gn2gone.RootBlocker) {
	const top = 30
	fmt.Fprintf(w, "\nRoot blockers of BLOCKED directories (%d; top %d by directories where they are the only root; --json lists all):\n", len(roots), min(top, len(roots)))
	fmt.Fprintln(w, "   sole  total  root")
	for i, r := range roots {
		if i == top {
			break
		}
		fmt.Fprintf(w, "  %5d  %5d  %s\n", r.Sole, r.Total, r.Root)
	}
}

func printEmptyGroups(w io.Writer, groups []*gn2gone.EmptyGroup, stats *gn2gone.Stats) {
	var unreferenced, referenced int
	for _, g := range groups {
		if len(g.Callers) == 0 && len(g.DynamicCallers) == 0 {
			unreferenced++
		} else {
			referenced++
		}
	}
	fmt.Fprintf(w, "Scanned %d GN files (%d string literals) in %.1fs (parsing %.1fs).\n",
		stats.Files, stats.Literals, stats.TotalTime.Seconds(), stats.ParseTime.Seconds())
	fmt.Fprintf(w, "%d empty test groups: %d with no GN callers, %d with callers.\n",
		len(groups), unreferenced, referenced)
	if len(groups) == 0 {
		return
	}
	fmt.Fprintln(w)
	for _, g := range groups {
		gen := ""
		if g.GeneratedHeader != "" {
			gen = fmt.Sprintf(", generated: %s", g.GeneratedHeader)
		}
		fmt.Fprintf(w, "  %s  (%s:%d, %s%s)\n", g.Label, g.File, g.Line, g.Region, gen)
		if len(g.Callers) == 0 && len(g.DynamicCallers) == 0 {
			fmt.Fprintln(w, "      (no GN callers)")
			continue
		}
		for _, c := range g.Callers {
			fmt.Fprintf(w, "      %s\n", c.String())
		}
		if len(g.DynamicCallers) > 0 {
			fmt.Fprintf(w, "      dynamic callers: %s\n", strings.Join(g.DynamicCallers, ", "))
		}
	}
}

// referencingTargets counts distinct targets (or files, for file-scope
// references) that block the directory.
func referencingTargets(r *gn2gone.DirReport) int {
	set := map[string]bool{}
	for _, b := range r.Blockers {
		set[b.File+" "+b.Enclosing] = true
	}
	return len(set)
}

func printFilesByRepo(w io.Writer, root string, files []string) {
	byRepo := map[string][]string{}
	for _, f := range files {
		dir := filepath.Dir(filepath.Join(root, f))
		for {
			if _, err := os.Stat(dir); err == nil {
				break
			}
			dir = filepath.Dir(dir)
		}
		repo := "(unknown repository)"
		if out, err := exec.Command("git", "-C", dir, "rev-parse", "--show-toplevel").Output(); err == nil {
			repo = strings.TrimSpace(string(out))
		}
		byRepo[repo] = append(byRepo[repo], f)
	}
	fmt.Fprintln(w, "\nTouched files by repository (commit each repository separately):")
	for _, repo := range sortedKeys(byRepo) {
		fmt.Fprintf(w, "  %s\n", repo)
		for _, f := range byRepo[repo] {
			fmt.Fprintf(w, "    %s\n", f)
		}
	}
}

func sortedKeys[V any](m map[string]V) []string {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}

func writeJSON(w io.Writer, v any) {
	enc := json.NewEncoder(w)
	enc.SetIndent("", "  ")
	if err := enc.Encode(v); err != nil {
		fatalf("%v", err)
	}
}

func fatalf(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "gn2gone: "+format+"\n", args...)
	os.Exit(1)
}
