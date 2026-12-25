// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package gn2gone

import (
	"path"
	"regexp"
	"slices"
	"sort"
	"strings"
)

// How says how a string literal was resolved to a sentinel directory.
type How string

const (
	// HowAbsolute: "//dir:target" or "//dir".
	HowAbsolute How = "absolute"
	// HowRelative: "sub/dir:target" or "../dir", resolved against the
	// containing BUILD.gn.
	HowRelative How = "relative"
	// HowLocal: ":target" in the same BUILD.gn.
	HowLocal How = "local"
	// HowVarSubstituted: "$var/dir:target", with `var` from //.gn.
	HowVarSubstituted How = "var_substituted"
	// HowDynamicPrefix: "//dir/$x...", "//dir:$x", or a "//dir/" + ...
	// concatenation, which might name any sentinel directory whose path starts
	// with the static text (or, after ":", any target in that directory).
	HowDynamicPrefix How = "dynamic_prefix"
	// HowDynamicLocal: ":$x..." or ":" + ... in the same BUILD.gn.
	HowDynamicLocal How = "dynamic_local"
)

// Tier says how precisely the reference was matched to a target.
type Tier string

const (
	// TierExact: the name matches a target defined in the directory.
	TierExact Tier = "exact"
	// TierPrefix: the name is a defined target name followed by "_", "-" or
	// ".", e.g. a template subtarget like ":foo_rust" for ":foo".
	TierPrefix Tier = "prefix"
	// TierDir: no specific target; conservatively refers to every synced
	// target in the directory.
	TierDir Tier = "dir"
)

// Ref is a string literal resolved to a sentinel directory.
type Ref struct {
	Lit *Literal
	// Dir is the sentinel directory, relative to the Fuchsia root.
	Dir string
	How How
	// RefName is the target name as written (after resolution), or "".
	RefName string
	Tier    Tier
	// Target is the matched target name (TierExact/TierPrefix), or "".
	Target string
	// Side is RegionAbove or RegionBelow for matched targets, "" for TierDir.
	Side Region
}

// HitsSynced reports whether the reference may point at a synced target.
func (r *Ref) HitsSynced() bool { return r.Side == RegionBelow || r.Tier == TierDir }

// maxDynamicDirs caps how many sentinel directories one dynamic string may
// block. Broader prefixes (like "//src/") are counted but not attributed.
const maxDynamicDirs = 50

var (
	labelChars   = regexp.MustCompile(`^[A-Za-z0-9_.+\-/:@]+$`)
	leadingVarRE = regexp.MustCompile(`^\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?(.*)$`)
)

// Resolver maps string literals to sentinel directories and targets.
type Resolver struct {
	sentinelDirs map[string]bool
	sortedDirs   []string
	below        map[string]map[string]bool
	above        map[string]map[string]bool
	vars         map[string]string
	// files indexes every file by path, for same-file variable
	// substitution.
	files map[string]*FileIndex
	// unattributed holds dynamic strings that may name a sentinel directory
	// but are not attributed to any: their static prefix is empty (e.g.
	// "//$x") or matches more than maxDynamicDirs sentinel directories.
	unattributed map[*Literal]bool
}

// Unattributed returns the dynamic strings that may name sentinel
// directories but block none, sorted by file and line.
func (r *Resolver) Unattributed() []*Literal {
	var out []*Literal
	for l := range r.unattributed {
		out = append(out, l)
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].File != out[j].File {
			return out[i].File < out[j].File
		}
		return out[i].Line < out[j].Line
	})
	return out
}

// NewResolver builds a resolver from the indexes of all files. Variables
// assigned a "//..." string literal in //.gn (typically in default_args) are
// substituted when a label starts with them.
func NewResolver(files []*FileIndex) *Resolver {
	return newResolver(files, false)
}

// newResolver builds a resolver over the sentinel directories or, if
// `allDirs`, over every directory with a BUILD.gn, where targets outside a
// synced section (above the sentinel or in a BUILD.gn without one) count as
// RegionAbove.
func newResolver(files []*FileIndex, allDirs bool) *Resolver {
	r := &Resolver{
		sentinelDirs: map[string]bool{},
		below:        map[string]map[string]bool{},
		above:        map[string]map[string]bool{},
		vars:         map[string]string{},
		files:        map[string]*FileIndex{},
		unattributed: map[*Literal]bool{},
	}
	for _, fi := range files {
		r.files[fi.Path] = fi
		if (allDirs || fi.IsSentinelFile()) && path.Base(fi.Path) == "BUILD.gn" {
			d := fi.Dir()
			r.sentinelDirs[d] = true
			r.below[d] = map[string]bool{}
			r.above[d] = map[string]bool{}
		}
	}
	for _, fi := range files {
		d := fi.Dir()
		if !r.sentinelDirs[d] || path.Base(fi.Path) != "BUILD.gn" {
			continue
		}
		for _, t := range fi.Targets {
			if t.Name == "" {
				continue
			}
			if t.Region == RegionBelow {
				r.below[d][t.Name] = true
			} else if t.Region == RegionAbove || t.Region == RegionExternal {
				r.above[d][t.Name] = true
			}
		}
	}
	for _, fi := range files {
		if fi.Path != ".gn" {
			continue
		}
		for _, l := range fi.Literals {
			key := l.InnerAttr
			if key == "" {
				key = l.Attr
			}
			if key != "" && strings.HasPrefix(l.Value, "//") && !l.InConcat {
				r.vars[key] = l.Value
			}
		}
	}
	for d := range r.sentinelDirs {
		r.sortedDirs = append(r.sortedDirs, d)
	}
	sort.Strings(r.sortedDirs)
	return r
}

// IsSentinelDir reports whether `dir` has a BUILD.gn with the sentinel.
func (r *Resolver) IsSentinelDir(dir string) bool { return r.sentinelDirs[dir] }

// SentinelDirs returns all sentinel directories, sorted.
func (r *Resolver) SentinelDirs() []string { return r.sortedDirs }

// dirsUnder returns the sentinel directories that a label starting with the
// static text "//" + `prefix` may name. The dynamic part may continue the
// last path component ("//sdk/fidl/fuchsia.$x"), so this matches by plain
// string prefix, not by whole path components. A trailing-slash prefix
// ("dir/") also matches "dir" itself, since GN accepts "//dir/" and
// "//dir/:target".
func (r *Resolver) dirsUnder(prefix string) []string {
	if strings.Trim(prefix, "/") == "" {
		return nil
	}
	var out []string
	if trimmed, ok := strings.CutSuffix(prefix, "/"); ok && r.sentinelDirs[trimmed] {
		out = append(out, trimmed)
	}
	for i := sort.SearchStrings(r.sortedDirs, prefix); i < len(r.sortedDirs); i++ {
		d := r.sortedDirs[i]
		if !strings.HasPrefix(d, prefix) {
			break
		}
		out = append(out, d)
	}
	return out
}

func (r *Resolver) match(dir, name string) (Tier, string, Region) {
	if r.below[dir][name] {
		return TierExact, name, RegionBelow
	}
	if r.above[dir][name] {
		return TierExact, name, RegionAbove
	}
	best, side := "", Region("")
	try := func(names map[string]bool, s Region) {
		for n := range names {
			if len(name) > len(n) && strings.HasPrefix(name, n) && strings.ContainsRune("_-.", rune(name[len(n)])) && len(n) > len(best) {
				best, side = n, s
			}
		}
	}
	try(r.below[dir], RegionBelow)
	try(r.above[dir], RegionAbove)
	if best != "" {
		return TierPrefix, best, side
	}
	return TierDir, "", ""
}

func (r *Resolver) ref(l *Literal, dir string, how How, name string) Ref {
	ref := Ref{Lit: l, Dir: dir, How: how, RefName: name, Tier: TierDir}
	if name != "" {
		ref.Tier, ref.Target, ref.Side = r.match(dir, name)
	}
	return ref
}

// stripToolchain removes a trailing "(toolchain)" from a label.
func stripToolchain(s string) string {
	if strings.HasSuffix(s, ")") {
		if i := strings.LastIndexByte(s, '('); i >= 0 {
			return s[:i]
		}
	}
	return s
}

// Resolve returns the sentinel directories and targets that `l` may name.
//
// Relative (and ":local") labels are resolved against the containing file's
// directory. For a .gni file this is an approximation: GN evaluates it in the
// directory of the importing BUILD.gn, which is almost always the .gni's own
// directory (e.g. a list of subdirectory names next to the BUILD.gn that
// iterates over it). Resolving there can only add blockers, never hide one
// that an importer in the same directory would see.
func (r *Resolver) Resolve(l *Literal) []Ref {
	return r.resolve(l, l.Target, l.Attr, true)
}

// ResolveAs resolves `l` as if it appeared in `target`'s `attr` attribute
// (so bare directory labels in `deps`, `public_deps`, and `data_deps` resolve
// to the directory's default target), without recording unattributed dynamic
// strings or applying whole-file bare-directory list resolution.
func (r *Resolver) ResolveAs(l *Literal, target *Target, attr string) []Ref {
	return r.resolve(l, target, attr, false)
}

func (r *Resolver) resolve(l *Literal, target *Target, attr string, inPlace bool) []Ref {
	s := l.Value
	if s == "" || strings.ContainsAny(s, " \t") {
		return nil
	}
	// A string appended to an existing value (`x += ".$suffix"`,
	// `_out += "." + ext`, `dir + ":tests"`) starts with whatever was there
	// before, so like "$dir:bin" it can't be placed. Only an absolute label
	// is kept, to stay conservative.
	if l.Suffix && !strings.HasPrefix(s, "//") {
		return nil
	}
	if l.Expr != "" {
		s = l.Expr
	}
	srcDir := path.Dir(l.File)
	relativeOK := l.Region != RegionDotGN
	s = stripToolchain(s)
	how := How("")
	if m := leadingVarRE.FindStringSubmatch(s); m != nil {
		if v, ok := r.vars[m[1]]; ok {
			v = strings.TrimSuffix(v, "/")
			rest := strings.TrimPrefix(m[2], "/")
			if v == "" || v == "/" {
				s = "//" + rest
			} else {
				s = v + "/" + rest
			}
			how = HowVarSubstituted
		}
	}
	// Labels with a dynamic part: "$x" interpolation, or an operand of `+`.
	if strings.IndexByte(s, '$') >= 0 || l.InConcat {
		return r.resolveDynamic(l, s, srcDir, relativeOK, inPlace)
	}
	if !labelChars.MatchString(s) {
		return nil
	}
	if how == "" {
		how = HowAbsolute
	}
	switch {
	case strings.HasPrefix(s, "//"):
		d, t, hasColon := strings.Cut(s[2:], ":")
		d = strings.TrimSuffix(d, "/")
		if !r.sentinelDirs[d] {
			return nil
		}
		if !hasColon {
			return r.resolveBareDir(l, target, attr, d, how, inPlace, false)
		}
		return []Ref{r.ref(l, d, how, t)}
	case !relativeOK:
		return nil
	case strings.HasPrefix(s, ":"):
		if !r.sentinelDirs[srcDir] {
			return nil
		}
		return []Ref{r.ref(l, srcDir, HowLocal, s[1:])}
	}
	d, t, hasColon := strings.Cut(s, ":")
	nd := path.Clean(path.Join(srcDir, d))
	if !r.sentinelDirs[nd] {
		return nil
	}
	if !hasColon {
		return r.resolveBareDir(l, target, attr, nd, HowRelative, inPlace, nd == srcDir)
	}
	// Reject an empty target after ":" on the same directory (e.g. ".:").
	if nd == srcDir && t == "" {
		return nil
	}
	return []Ref{r.ref(l, nd, HowRelative, t)}
}

// maxSubstDepth and maxExpansions bound same-file variable substitution.
const (
	maxSubstDepth = 4
	maxExpansions = 16
)

// resolveDynamic resolves `s`, the value of `l` (or its rendered `+`
// chain), which has a dynamic part.
func (r *Resolver) resolveDynamic(l *Literal, s, srcDir string, relativeOK, recordUnattributed bool) []Ref {
	static, tail := s, ""
	dyn := strings.IndexByte(s, '$')
	if dyn >= 0 {
		static = s[:dyn]
		tail = dynamicTail(s)
	}
	// A string starting with the dynamic part ("$dir:bin", "$x/foo") can't
	// be placed. When it iterates over a list of directories, the list
	// entries themselves block those directories (see bareDirName).
	// Counting these as unattributed would drown the signal: thousands
	// are `${target_name}:...` in templates.
	if !labelChars.MatchString(static) {
		return nil
	}
	switch {
	case strings.HasPrefix(static, "//"):
		return r.dynamicPrefix(l, static[2:], tail, recordUnattributed)
	case !relativeOK || strings.HasPrefix(static, "/"):
		// "/..." is a file system path, not a label.
		return nil
	case strings.HasPrefix(static, ":"):
		if r.sentinelDirs[srcDir] {
			return []Ref{r.ref(l, srcDir, HowDynamicLocal, "")}
		}
		return nil
	}
	// A relative static start ("sub/$x:tests", "tests/" + name).
	if dyn >= 0 && !l.InTemplate {
		budget := maxExpansions
		if exps, expanded := expandString(r.files[l.File], s, l.Line, 0, 0, &budget); expanded {
			var refs []Ref
			seen := map[string]bool{}
			for _, e := range exps {
				e = stripToolchain(e)
				est, etail := e, ""
				if edyn := strings.IndexByte(e, '$'); edyn >= 0 {
					est, etail = e[:edyn], dynamicTail(e)
				}
				if !labelChars.MatchString(est) {
					continue
				}
				// A static expansion is still a prefix (the value may be
				// appended to later).
				for _, ref := range r.dynamicPrefix(l, relativeStatic(srcDir, est), etail, recordUnattributed) {
					if !seen[ref.Dir] {
						seen[ref.Dir] = true
						refs = append(refs, ref)
					}
				}
			}
			return refs
		}
	}
	return r.dynamicPrefix(l, relativeStatic(srcDir, static), tail, recordUnattributed)
}

// expandString expands the first substitutable variable in `s[from:]` (at
// `useLine` in `fi`), recursing into both the variable's own RHS (at its
// assignment line, from offset 0) and any remaining interpolations in the
// suffix past the substituted value, bounded by maxSubstDepth and the shared
// cumulative `budget`. It returns (exps, true) only if at least one
// substitution happened without exceeding depth/budget or splicing a
// "/"-leading value after a non-empty prefix.
func expandString(fi *FileIndex, s string, useLine, from, depth int, budget *int) ([]string, bool) {
	rel := strings.IndexByte(s[from:], '$')
	if rel < 0 {
		return nil, false
	}
	dyn := from + rel
	name, end := interpolationAt(s, dyn)
	if name == "" {
		return nil, false
	}
	assigns, ok := fi.substitutable(name, useLine)
	if !ok {
		return nil, false
	}
	if depth >= maxSubstDepth {
		*budget = -1
		return nil, false
	}
	prefix, suffix := s[:dyn], s[end:]
	var out []string
	for _, a := range assigns {
		vals := []string{a.Value}
		if strings.IndexByte(a.Value, '$') >= 0 {
			if sub, subOK := expandString(fi, a.Value, a.Line, 0, depth+1, budget); subOK {
				vals = sub
			} else if *budget < 0 {
				return nil, false
			}
		}
		for _, v := range vals {
			if prefix != "" && strings.HasPrefix(v, "/") {
				*budget = -1
				return nil, false
			}
			combined := prefix + v + suffix
			if strings.IndexByte(suffix, '$') >= 0 {
				if more, moreOK := expandString(fi, combined, useLine, len(prefix)+len(v), depth+1, budget); moreOK {
					out = append(out, more...)
					continue
				} else if *budget < 0 {
					return nil, false
				}
			}
			*budget--
			if *budget < 0 {
				return nil, false
			}
			out = append(out, combined)
		}
	}
	return out, len(out) > 0
}

var identRE = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)

// interpolationAt parses the interpolation starting at s[i] == '$'. It
// returns the variable name if it is a plain "$name" or "${name}" (""
// otherwise) and the index just past it.
func interpolationAt(s string, i int) (string, int) {
	j := i + 1
	if j < len(s) && s[j] == '{' {
		k := strings.IndexByte(s[j:], '}')
		if k < 0 {
			return "", len(s)
		}
		inner := s[j+1 : j+k]
		if identRE.MatchString(inner) {
			return inner, j + k + 1
		}
		return "", j + k + 1
	}
	if strings.HasPrefix(s[j:], "0x") {
		// "$0xFF" is a byte escape.
		return "", min(len(s), j+4)
	}
	if j < len(s) && (s[j] == '_' || ('a' <= s[j] && s[j] <= 'z') || ('A' <= s[j] && s[j] <= 'Z')) {
		for j < len(s) && (s[j] == '_' || ('a' <= s[j] && s[j] <= 'z') || ('A' <= s[j] && s[j] <= 'Z') || ('0' <= s[j] && s[j] <= '9')) {
			j++
		}
		return s[i+1 : j], j
	}
	return "", j
}

// dynamicTail returns the static directory text after the last
// interpolation before any ":" in `s` (plus ":" when `s` has one). Cutting
// at ":" keeps target-name text after a later interpolation (such as
// "//a/${x}:${y}/bar", since GN allows "/" in target names) from being read
// as a directory segment.
func dynamicTail(s string) string {
	dirPart, _, hasColon := strings.Cut(s, ":")
	end := 0
	for i := 0; i < len(dirPart); i++ {
		if dirPart[i] == '$' {
			_, end = interpolationAt(dirPart, i)
			i = end - 1
		}
	}
	if hasColon {
		return dirPart[end:] + ":"
	}
	return dirPart[end:]
}

// tailMatches reports whether sentinel directory `d`, found by static prefix
// `static`, fits trailing static text `tail` of the same label, which is
// `static` + (dynamic part) + `tail`. Assuming the dynamic part holds no
// ":": if `tail` has ":", the directory ends with the part of `tail`
// before it (minus any trailing "/"); otherwise, if `tail` has "/", the
// directory (which may continue past `tail`) contains `tail` after `static`.
// Other tails, and tails with "." or ".." components, don't constrain the
// directory.
func tailMatches(d, static, tail string) bool {
	dirTail, _, hasColon := strings.Cut(tail, ":")
	if hasColon {
		dirTail = strings.TrimRight(dirTail, "/")
	}
	if !strings.Contains(dirTail, "/") && !(hasColon && dirTail != "") {
		return true
	}
	for _, seg := range strings.Split(dirTail, "/") {
		if seg == "." || seg == ".." {
			return true
		}
	}
	// GN collapses "//" when an interpolation expands to "", and
	// relativeStatic appends "/" to "." (e.g. ".$suffix/foo:bar"), so a
	// trailing "/" on `static` and a leading "/" on `dirTail` can be one.
	if strings.HasSuffix(static, "/") && strings.HasPrefix(dirTail, "/") {
		static = static[:len(static)-1]
	}
	if hasColon {
		return len(d) >= len(static)+len(dirTail) && strings.HasSuffix(d, dirTail)
	}
	return len(d) >= len(static) && strings.Contains(d[len(static):]+"/", dirTail)
}

// bareDirName returns the target name for a label without ":" ("//dir" or
// "dir"). Used directly as a dependency, it means the directory's default
// target (named like the directory). Anywhere else, typically a list of
// directories that a `foreach` turns into "${dir}:tests" or "$dir:bin", it
// may stand for any target in the directory, so "" (TierDir) is returned.
func bareDirName(l *Literal, dir string) string {
	return bareDirNameAs(l, l.Target, l.Attr, dir)
}

func bareDirNameAs(l *Literal, target *Target, attr, dir string) string {
	if target != nil && l.InnerAttr == "" && isDepAttr(attr) {
		return path.Base(dir)
	}
	return ""
}

// resolveBareDir resolves a label without ":" ("//dir" or "dir") in `dir`.
// Direct target dep attributes mean the directory's default target. When
// `useListVars` is true, entries of a tracked file-scope literal-list variable
// in the same BUILD.gn (see FileIndex.bareDirTargets) resolve to the union of
// target names the variable's uses actually form. Otherwise it falls back
// conservatively to TierDir (or nil for a same-directory bare label such as
// `include_dirs = [ "." ]`).
func (r *Resolver) resolveBareDir(l *Literal, target *Target, attr, dir string, how How, useListVars, sameDir bool) []Ref {
	if t := bareDirNameAs(l, target, attr, dir); t != "" {
		return []Ref{r.ref(l, dir, how, t)}
	}
	var names []string
	var ok bool
	if useListVars {
		names, ok = r.files[l.File].bareDirTargets(l, dir)
	}
	if !ok {
		if sameDir {
			return nil
		}
		return []Ref{r.ref(l, dir, how, "")}
	}
	type refKey struct {
		tier   Tier
		target string
		side   Region
	}
	var refs []Ref
	seen := make(map[refKey]int, len(names))
	for _, name := range names {
		ref := r.ref(l, dir, how, name)
		k := refKey{ref.Tier, ref.Target, ref.Side}
		if idx, ok := seen[k]; ok {
			// Prefer a non-test subtarget over a test subtarget so
			// dual-test checks still see that GN builds the target.
			if isSubTestRef(refs[idx]) && !isSubTestRef(ref) {
				refs[idx] = ref
			}
			continue
		}
		seen[k] = len(refs)
		refs = append(refs, ref)
	}
	return refs
}

// relativeStatic turns the static start of a relative label into a
// root-relative static start for dynamicPrefix, keeping a trailing partial
// path component ("rea" in "rea$x") or a trailing "/" or ":".
func relativeStatic(srcDir, static string) string {
	dirPart, rest, hasColon := strings.Cut(static, ":")
	if hasColon {
		return path.Clean(path.Join(srcDir, dirPart)) + ":" + rest
	}
	if static == "" {
		return ""
	}
	joined := path.Clean(path.Join(srcDir, static))
	// A trailing "." or ".." is a whole directory, not a partial component:
	// ".$suffix" must not turn into the parent directory's name as a prefix.
	if b := path.Base(static); strings.HasSuffix(static, "/") || b == "." || b == ".." {
		if joined == "." {
			return ""
		}
		joined += "/"
	}
	return joined
}

// dynamicPrefix handles a label of which only the start, "//" + `static`, is
// known, and possibly its end, `tail` (see tailMatches). If `static` contains
// ":", the directory is fully known and only the target name is dynamic.
// Otherwise the label may name any sentinel directory starting with `static`
// that fits `tail`. A label that may name more than maxDynamicDirs such
// directories, or whose `static` is empty, is unattributed.
func (r *Resolver) dynamicPrefix(l *Literal, static, tail string, recordUnattributed bool) []Ref {
	if d, _, hasColon := strings.Cut(static, ":"); hasColon {
		d = strings.TrimSuffix(d, "/")
		if !r.sentinelDirs[d] {
			return nil
		}
		return []Ref{r.ref(l, d, HowDynamicPrefix, "")}
	}
	dirs := r.dirsUnder(static)
	if tail != "" {
		dirs = slices.DeleteFunc(dirs, func(d string) bool { return !tailMatches(d, static, tail) })
	}
	if strings.Trim(static, "/") == "" || len(dirs) > maxDynamicDirs {
		if recordUnattributed {
			r.unattributed[l] = true
		}
		return nil
	}
	var refs []Ref
	for _, d := range dirs {
		refs = append(refs, r.ref(l, d, HowDynamicPrefix, ""))
	}
	return refs
}
