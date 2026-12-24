// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package gn2gone

import (
	"fmt"
	"maps"
	"path"
	"slices"
	"sort"
	"strings"
)

// StateBlockedByDeadGN: every GN reference to the synced targets comes,
// directly or through other BLOCKED synced directories, from hand-written GN
// code that nothing live uses. Reported by `scan` by default (disabled with
// `--follow=false`).
const StateBlockedByDeadGN State = "BLOCKED_BY_DEAD_GN"

// Confidence says how sure liveness analysis is that a hand-written target is
// dead when nothing in GN references it.
type Confidence string

const (
	// ConfidenceHigh: a library, component, or bootfs_files_for_assembly,
	// which nothing builds on its own.
	ConfidenceHigh Confidence = "high"
	// ConfidenceMedium: a testonly group, which `fx build`, `fx test`, or
	// infra may still name directly.
	ConfidenceMedium Confidence = "medium"
)

// DeadTarget is hand-written GN code that blocks a directory but that
// nothing live references.
type DeadTarget struct {
	// Label is "//dir:name", or "<file> (file scope)".
	Label      string     `json:"label"`
	Kind       string     `json:"kind"`
	Confidence Confidence `json:"confidence"`
}

func (d DeadTarget) String() string {
	return fmt.Sprintf("%s (%s, %s)", d.Label, d.Kind, d.Confidence)
}

// GlueTarget is a hand-written target above the sentinel that blocks its own
// directory and has a same-name rule in the directory's BUILD.bazel.
type GlueTarget struct {
	Name     string `json:"name"`
	Template string `json:"template"`
	// Consumers are the GN references to it, as "file:line enclosing".
	Consumers []string `json:"consumers,omitempty"`
}

// RootBlocker counts the live BLOCKED directories that a root blocker (see
// Index.Follow) blocks.
type RootBlocker struct {
	Root string `json:"root"`
	// Sole counts directories where it is the only root blocker.
	Sole int `json:"sole"`
	// Total counts directories where it is one of the root blockers.
	Total int `json:"total"`
}

type nodeKind byte

const (
	nodeRoot nodeKind = iota
	nodeTarget
	nodeDir
	nodeFile
)

// liveNode is a node of the liveness graph: a hand-written target, a synced
// directory, the file scope of a BUILD.gn, or the root (code that is always
// live).
type liveNode struct {
	kind nodeKind
	t    *Target
	s    string
}

var rootNode = liveNode{kind: nodeRoot}

// sourceOf returns the node that literal `l` belongs to.
func sourceOf(l *Literal) liveNode {
	switch {
	case l.Region == RegionGNI || l.Region == RegionDotGN || l.InTemplate:
		return rootNode
	case l.Region == RegionBelow:
		return liveNode{kind: nodeDir, s: path.Dir(l.File)}
	case l.Target == nil:
		return liveNode{kind: nodeFile, s: l.File}
	case opaqueTarget(l.Target):
		return rootNode
	}
	return liveNode{kind: nodeTarget, t: l.Target}
}

// opaqueTarget reports whether `t` can't be named reliably: no literal
// name, or defined in a loop, template, or the root BUILD.gn.
func opaqueTarget(t *Target) bool {
	return t.Name == "" || strings.Contains(t.Name, "$") || t.InLoop || t.InTemplate || path.Dir(t.File) == "."
}

// deadComponentTemplates are component templates that aren't built on their
// own (only inside a package or driver bundle). Keep narrow; widen only with
// data.
var deadComponentTemplates = map[string]bool{
	"fuchsia_component":          true,
	"fuchsia_driver_component":   true,
	"fuchsia_component_manifest": true,
}

// deadKind returns the kind and confidence of a hand-written target that is
// dead when nothing live references it, or false for targets that may be
// built on their own (packages, binaries, tests, actions, other groups).
func deadKind(t *Target) (string, Confidence, bool) {
	tmpl := strings.ToLower(t.Template)
	switch {
	case tmpl == "bootfs_files_for_assembly":
		return "bootfs glue", ConfidenceHigh, true
	case isLibrary(t):
		return "library", ConfidenceHigh, true
	case deadComponentTemplates[tmpl]:
		return "component", ConfidenceHigh, true
	case tmpl == "group" && t.TestOnly:
		return "testonly group", ConfidenceMedium, true
	}
	return "", "", false
}

func targetLabel(t *Target) string {
	return "//" + path.Dir(t.File) + ":" + t.Name
}

// liveness is the result of the liveness analysis.
type liveness struct {
	idx    *Index
	reps   map[string]*DirReport
	live   map[liveNode]bool
	refsTo map[*Target][]*Literal
	// fileTargets holds each BUILD.gn's named hand-written targets.
	fileTargets    map[string][]*Target
	rejectedCycles map[string]bool
}

// Follow follows blockers transitively. A hand-written target is live if
// something could build it on its own (see deadKind) or a live node
// references it; a BUILD.gn's file scope is live if a target in it is (or it
// has none); a synced directory is live if it stays synced (any state but
// READY and BLOCKED) or, when BLOCKED, if a blocker comes from a live node.
// References to hand-written targets come from a resolver over every
// BUILD.gn directory; like `scan`, dynamic labels with an empty or too broad
// static start reach nothing. References outside GN aren't seen.
//
// If `apply`, BLOCKED directories that aren't live become
// BLOCKED_BY_DEAD_GN with DeadGN, DeadVia, and Confidence set, and BLOCKED
// directories blocked only by their own above-sentinel targets, all of which
// BUILD.bazel also defines, get GlueInBazel. When `rank` is true, Follow
// returns the root blockers of live BLOCKED directories (see RootBlocker),
// most sole first; otherwise it returns nil.
func (idx *Index) Follow(reps []*DirReport, apply, rank bool) []RootBlocker {
	lv := idx.computeLiveness(reps)
	if apply {
		for _, r := range reps {
			if r.State != StateBlocked {
				continue
			}
			if !lv.live[liveNode{kind: nodeDir, s: r.Dir}] {
				lv.markDead(r)
			} else {
				r.GlueInBazel = lv.glue(r)
			}
		}
	}
	if !rank {
		return nil
	}
	return lv.rank(reps)
}

func (idx *Index) computeLiveness(reps []*DirReport) *liveness {
	lv := &liveness{
		idx:         idx,
		reps:        map[string]*DirReport{},
		live:        map[liveNode]bool{},
		refsTo:      map[*Target][]*Literal{},
		fileTargets: map[string][]*Target{},
	}
	for _, r := range reps {
		lv.reps[r.Dir] = r
	}
	keeps := map[liveNode][]liveNode{}
	seeds := []liveNode{rootNode}
	byName := map[string]map[string][]*Target{}
	for _, fi := range idx.Files {
		base := path.Base(fi.Path)
		if base != "BUILD.gn" {
			// Seed other .gn files (such as BUILDCONFIG.gn) as live; they have
			// no indexed targets in fileTargets.
			if !strings.HasSuffix(fi.Path, ".gni") && base != ".gn" {
				seeds = append(seeds, liveNode{kind: nodeFile, s: fi.Path})
			}
			continue
		}
		if fi.IsSentinelFile() {
			// A live synced section can read file-scope variables above the sentinel.
			nDir := liveNode{kind: nodeDir, s: fi.Dir()}
			keeps[nDir] = append(keeps[nDir], liveNode{kind: nodeFile, s: fi.Path})
		}
		for _, t := range fi.Targets {
			if t.Region == RegionBelow {
				continue
			}
			if t.Name == "" {
				// Unnamed hand-written targets (e.g. in a loop) can't be
				// matched by name, so keep the file scope live.
				seeds = append(seeds, liveNode{kind: nodeFile, s: fi.Path})
				continue
			}
			d := fi.Dir()
			if byName[d] == nil {
				byName[d] = map[string][]*Target{}
			}
			byName[d][t.Name] = append(byName[d][t.Name], t)
			lv.fileTargets[fi.Path] = append(lv.fileTargets[fi.Path], t)
		}
		if len(lv.fileTargets[fi.Path]) == 0 {
			seeds = append(seeds, liveNode{kind: nodeFile, s: fi.Path})
		}
	}

	all := newResolver(idx.Files, true)
	for _, fi := range idx.Files {
		for _, l := range fi.Literals {
			if IsBazelLabel(l) {
				continue
			}
			src := sourceOf(l)
			for _, r := range all.Resolve(l) {
				var dests []*Target
				switch {
				case r.Tier == TierDir:
					dests = lv.fileTargets[path.Join(r.Dir, "BUILD.gn")]
				default:
					// Look up by name regardless of r.Side: a directory can
					// define the same target name both above and below the
					// sentinel, and Resolver prefers below.
					dests = byName[r.Dir][r.Target]
				}
				for _, t := range dests {
					if src.kind == nodeTarget && src.t == t {
						continue
					}
					keeps[src] = append(keeps[src], liveNode{kind: nodeTarget, t: t})
					lv.refsTo[t] = append(lv.refsTo[t], l)
				}
			}
		}
	}
	for _, r := range reps {
		switch r.State {
		case StateBlocked:
			for _, b := range r.Blockers {
				src := sourceOf(b.lit)
				keeps[src] = append(keeps[src], liveNode{kind: nodeDir, s: r.Dir})
			}
		case StateReady:
		default:
			seeds = append(seeds, liveNode{kind: nodeDir, s: r.Dir})
		}
	}
	// Any cycle unit still BLOCKED here was rejected by ScanAll (dual-tested
	// or unwired tests); seed it live so it isn't misreported as dead GN.
	lv.rejectedCycles = map[string]bool{}
	for _, members := range cycleUnits(reps) {
		for _, d := range members {
			lv.rejectedCycles[d] = true
			seeds = append(seeds, liveNode{kind: nodeDir, s: d})
		}
	}
	for f, ts := range lv.fileTargets {
		for _, t := range ts {
			n := liveNode{kind: nodeTarget, t: t}
			keeps[n] = append(keeps[n], liveNode{kind: nodeFile, s: f})
		}
	}
	// Seed all conditional targets sharing a label together: if any branch is
	// live-seeded (e.g. a group in one branch and a library in another), the
	// label itself may be a build root.
	for _, names := range byName {
		for _, ts := range names {
			liveSeed := false
			for _, t := range ts {
				if _, _, ok := deadKind(t); !ok || opaqueTarget(t) {
					liveSeed = true
					break
				}
			}
			if liveSeed {
				for _, t := range ts {
					seeds = append(seeds, liveNode{kind: nodeTarget, t: t})
				}
			}
		}
	}
	for len(seeds) > 0 {
		n := seeds[len(seeds)-1]
		seeds = seeds[:len(seeds)-1]
		if lv.live[n] {
			continue
		}
		lv.live[n] = true
		seeds = append(seeds, keeps[n]...)
	}

	return lv
}

// markDead sets `r` (a dead BLOCKED directory) to BLOCKED_BY_DEAD_GN, with
// every dead hand-written target and synced directory reached backward along
// its blocker chains. A directory with no dead hand-written target (blocked
// only by READY directories, which `unsync --waves` clears) stays BLOCKED.
func (lv *liveness) markDead(r *DirReport) {
	dead, via, conf := lv.deadChain(liveNode{kind: nodeDir, s: r.Dir}, r.Dir)
	if len(dead) == 0 {
		return
	}
	r.State = StateBlockedByDeadGN
	r.DeadGN = dead
	r.DeadVia = via
	r.Confidence = conf
}

// deadChain walks backward from dead node `start` along blocker and reference
// edges, returning every dead hand-written target reached, every dead synced
// directory traversed other than `excludeDir`, and the lowest confidence among
// those targets. If `start` is live or no dead hand-written target is reached
// (for example when blocked only by READY directories), it returns nil, nil, "".
func (lv *liveness) deadChain(start liveNode, excludeDir string) ([]DeadTarget, []string, Confidence) {
	if start.kind == nodeRoot || lv.live[start] {
		return nil, nil, ""
	}
	targets := map[string]DeadTarget{}
	via := map[string]bool{}
	seen := map[liveNode]bool{}
	var queue []liveNode
	enqueue := func(n liveNode) {
		if n.kind == nodeRoot || lv.live[n] || seen[n] {
			return
		}
		seen[n] = true
		if n.kind == nodeDir && n.s != excludeDir {
			via["//"+n.s] = true
		}
		queue = append(queue, n)
	}
	enqueue(start)
	for len(queue) > 0 {
		cur := queue[0]
		queue = queue[1:]
		switch cur.kind {
		case nodeDir:
			rep := lv.reps[cur.s]
			if rep == nil {
				continue
			}
			for _, b := range rep.Blockers {
				enqueue(sourceOf(b.lit))
			}
		case nodeTarget:
			kind, conf, _ := deadKind(cur.t)
			lbl := targetLabel(cur.t)
			if prev, ok := targets[lbl]; !ok || (prev.Confidence == ConfidenceHigh && conf == ConfidenceMedium) {
				targets[lbl] = DeadTarget{Label: lbl, Kind: kind, Confidence: conf}
			}
			for _, l := range lv.refsTo[cur.t] {
				enqueue(sourceOf(l))
			}
		case nodeFile:
			conf := ConfidenceHigh
			for _, t := range lv.fileTargets[cur.s] {
				if _, c, _ := deadKind(t); c == ConfidenceMedium {
					conf = ConfidenceMedium
				}
				enqueue(liveNode{kind: nodeTarget, t: t})
			}
			// Mirror the sentinel `nodeDir -> nodeFile` edge so a dead
			// sentinel dir and its upstream dead callers aren't missed.
			if rep := lv.reps[path.Dir(cur.s)]; rep != nil && (rep.State == StateBlocked || rep.State == StateBlockedByDeadGN) {
				enqueue(liveNode{kind: nodeDir, s: rep.Dir})
			}
			label := cur.s + " (file scope)"
			targets[label] = DeadTarget{Label: label, Kind: "file scope", Confidence: conf}
		}
	}
	if len(targets) == 0 {
		return nil, nil, ""
	}
	conf := ConfidenceHigh
	dead := make([]DeadTarget, 0, len(targets))
	for _, k := range slices.Sorted(maps.Keys(targets)) {
		dead = append(dead, targets[k])
		if targets[k].Confidence == ConfidenceMedium {
			conf = ConfidenceMedium
		}
	}
	var viaList []string
	if len(via) > 0 {
		viaList = slices.Sorted(maps.Keys(via))
	}
	return dead, viaList, conf
}

// glue returns the glue targets of live BLOCKED `r` if every blocker comes
// from a named hand-written target above its own sentinel that BUILD.bazel
// also defines, or nil.
func (lv *liveness) glue(r *DirReport) []GlueTarget {
	gnFile := path.Join(r.Dir, "BUILD.gn")
	targets := map[string][]*Target{}
	seenTarget := map[*Target]bool{}
	for _, b := range r.Blockers {
		l := b.lit
		if l.File != gnFile || l.Region != RegionAbove || l.Target == nil || opaqueTarget(l.Target) {
			return nil
		}
		if !seenTarget[l.Target] {
			seenTarget[l.Target] = true
			targets[l.Target.Name] = append(targets[l.Target.Name], l.Target)
		}
	}
	if len(targets) == 0 || lv.idx.Wiring == nil {
		return nil
	}
	rules := lv.idx.Wiring.pkg(r.Dir).rules
	var out []GlueTarget
	for _, name := range slices.Sorted(maps.Keys(targets)) {
		rule := rules[name]
		if rule == nil || slices.ContainsFunc(rule.strings, func(s string) bool {
			return strings.Contains(s, "@gn_targets//")
		}) {
			return nil
		}
		ts := targets[name]
		g := GlueTarget{Name: name, Template: ts[0].Template}
		for _, t := range ts {
			for _, l := range lv.refsTo[t] {
				if l.File == gnFile && l.Region == RegionBelow {
					continue
				}
				g.Consumers = append(g.Consumers, strings.TrimSpace(fmt.Sprintf("%s:%d %s", l.File, l.Line, enclosing(l.Target))))
			}
		}
		sort.Strings(g.Consumers)
		g.Consumers = slices.Compact(g.Consumers)
		out = append(out, g)
	}
	return out
}

// rootLabel names the root blocker behind blocker literal `l` from live
// source `src`.
func rootLabel(src liveNode, l *Literal) string {
	switch src.kind {
	case nodeTarget:
		return fmt.Sprintf("%s [%s]", targetLabel(src.t), src.t.Template)
	case nodeFile:
		return src.s + " (file scope)"
	}
	switch {
	case l.Region == RegionGNI:
		name := l.Attr
		if name == "" {
			name = "(file scope)"
		}
		return l.File + " " + name
	case l.Region == RegionDotGN:
		return "//.gn"
	case l.Target != nil:
		return fmt.Sprintf("%s %s", l.File, enclosing(l.Target))
	}
	return l.File + " (template)"
}

// rank follows the live blockers of each live BLOCKED directory through
// BLOCKED synced directories to its root blockers: live hand-written
// targets, file scopes, `.gni` variables, and other always-live code, or a
// synced directory that stays synced.
func (lv *liveness) rank(reps []*DirReport) []RootBlocker {
	sole := map[string]int{}
	total := map[string]int{}
	for _, r := range reps {
		if r.State != StateBlocked || !lv.live[liveNode{kind: nodeDir, s: r.Dir}] {
			continue
		}
		roots := map[string]bool{}
		seen := map[string]bool{r.Dir: true}
		queue := []*DirReport{r}
		for len(queue) > 0 {
			cur := queue[0]
			queue = queue[1:]
			for _, b := range cur.Blockers {
				src := sourceOf(b.lit)
				if !lv.live[src] {
					continue
				}
				if src.kind != nodeDir {
					roots[rootLabel(src, b.lit)] = true
					continue
				}
				next := lv.reps[src.s]
				switch {
				case next == nil:
				case lv.rejectedCycles[src.s]:
					roots[fmt.Sprintf("//%s (BLOCKED cycle)", src.s)] = true
				case next.State == StateBlocked:
					if !seen[src.s] {
						seen[src.s] = true
						queue = append(queue, next)
					}
				default:
					roots[fmt.Sprintf("//%s (%s)", src.s, next.State)] = true
				}
			}
		}
		for root := range roots {
			total[root]++
			if len(roots) == 1 {
				sole[root]++
			}
		}
	}
	var out []RootBlocker
	for root, n := range total {
		out = append(out, RootBlocker{Root: root, Sole: sole[root], Total: n})
	}
	sort.Slice(out, func(i, j int) bool {
		a, b := out[i], out[j]
		if a.Sole != b.Sole {
			return a.Sole > b.Sole
		}
		if a.Total != b.Total {
			return a.Total > b.Total
		}
		return a.Root < b.Root
	})
	return out
}
