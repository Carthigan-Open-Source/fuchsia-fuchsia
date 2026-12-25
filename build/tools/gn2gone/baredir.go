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

var identTokenRE = regexp.MustCompile(`[A-Za-z_][A-Za-z0-9_]*`)

type bareDirInfo struct {
	hasDefault bool
	suffixes   []string // sorted, deduplicated
}

type bareDirCand struct {
	bareDirInfo
	assign  *Node
	invalid bool
}

type targetDeps struct {
	written []*bareDirCand
	readDep bool
}

type bareDirAnalyzer struct {
	fi         *FileIndex
	cands      map[string]*bareDirCand
	hasForward bool
}

func isDepAttr(attr string) bool {
	return attr == "deps" || attr == "public_deps" || attr == "data_deps"
}

// bareDirTargets returns the sorted, deduplicated target names referenced for
// bare-directory literal `l` (pointing to `dir`) when `l` belongs to a tracked
// file-scope literal-list variable in the same BUILD.gn. ok == false means
// callers must keep the TierDir fallback.
func (fi *FileIndex) bareDirTargets(l *Literal, dir string) ([]string, bool) {
	if fi == nil || l.Target != nil || l.InnerAttr != "" || l.CallArgOf != "" || l.InConcat {
		return nil, false
	}
	info, ok := fi.bareDirLists[l.Attr]
	if !ok {
		return nil, false
	}
	names := slices.Clone(info.suffixes)
	if info.hasDefault {
		names = append(names, path.Base(dir))
		sort.Strings(names)
		names = slices.Compact(names)
	}
	return names, true
}

// analyzeBareDirLists narrows single-assignment, unconditional, file-scope
// string-literal list variables in BUILD.gn files, reusing FileIndex's
// VarAssigns, DefAssignLine, NoSubst, FileScopeForward, and ImportLines (via
// substitutable). Every use must be a variable or `+` list expression
// assigned/appended to a target's `deps`, `public_deps`, or `data_deps`, or
// `foreach(item, var)` assigning/appending the item or static `:target`
// suffixes (with optional trailing `(toolchain)`) to those attributes.
// `ACCESSOR` mutations, `forward_variables_from` anywhere in the file
// (including inside templates), indexing, interpolation, subtraction, a target
// reading back `deps`/`public_deps`/`data_deps` (other than `defined(...)`),
// or any unhandled use keeps the conservative TierDir fallback.
func analyzeBareDirLists(fi *FileIndex, tree *Node) {
	if tree == nil || fi.FileScopeForward || path.Base(fi.Path) != "BUILD.gn" {
		return
	}
	cands := map[string]*bareDirCand{}
	for _, n := range tree.Child {
		if n.Type != "BINARY" || n.Value != "=" || len(n.Child) != 2 || n.Child[0].Type != "IDENTIFIER" || !isLiteralList(n.Child[1]) {
			continue
		}
		name := n.Child[0].Value
		if !fi.NoSubst[name] && len(fi.VarAssigns[name]) == 1 && fi.DefAssignLine[name] == n.endLine() {
			cands[name] = &bareDirCand{assign: n}
		}
	}
	if len(cands) == 0 {
		return
	}
	a := &bareDirAnalyzer{fi: fi, cands: cands}
	a.checkUses(tree, nil, false)
	if a.hasForward {
		return
	}
	for name, c := range cands {
		if c.invalid || (!c.hasDefault && len(c.suffixes) == 0) {
			continue
		}
		sort.Strings(c.suffixes)
		c.suffixes = slices.Compact(c.suffixes)
		if fi.bareDirLists == nil {
			fi.bareDirLists = map[string]*bareDirInfo{}
		}
		fi.bareDirLists[name] = &c.bareDirInfo
	}
}

func (a *bareDirAnalyzer) checkUses(n *Node, target *targetDeps, inRestricted bool) {
	if n == nil || n.Type == "BLOCK_COMMENT" {
		return
	}
	switch n.Type {
	case "BLOCK":
		for _, c := range n.Child {
			a.checkUses(c, target, inRestricted)
		}
	case "CONDITION":
		if len(n.Child) > 0 {
			a.markOpaque(n.Child[0], target)
			for _, c := range n.Child[1:] {
				a.checkUses(c, target, inRestricted)
			}
		}
	case "BINARY":
		if (n.Value != "=" && n.Value != "+=" && n.Value != "-=") || len(n.Child) != 2 {
			a.markOpaque(n, target)
			return
		}
		lhs, rhs := n.Child[0], n.Child[1]
		if lhs.Type == "IDENTIFIER" && !inRestricted {
			if c := a.cands[lhs.Value]; c != nil && c.assign == n {
				a.markOpaque(rhs, target)
				return
			}
			if target != nil && isDepAttr(lhs.Value) && (n.Value == "=" || n.Value == "+=") && a.recordPlusDeps(rhs, n.Line(), target) {
				return
			}
		} else if lhs.Type == "ACCESSOR" {
			a.markOpaque(lhs, target)
		}
		a.markOpaque(rhs, target)
	case "FUNCTION":
		if n.Value == "forward_variables_from" {
			a.hasForward = true
			return
		}
		if _, ok := definedIdent(n); ok {
			a.markOpaque(n, target)
			return
		}
		if loopVar, listExpr, block, ok := foreachParts(n); ok {
			if c := a.cands[loopVar]; c != nil {
				c.invalid = true
			}
			var suffixes []string
			var hasDefault bool
			if !inRestricted && listExpr.Type == "IDENTIFIER" && a.cands[listExpr.Value] != nil && analyzeLoopBody(block, loopVar, target != nil, &suffixes, &hasDefault) && (hasDefault || len(suffixes) > 0) {
				a.recordUse(listExpr.Value, n.Line(), suffixes, hasDefault, target)
				a.checkUses(block, target, inRestricted)
				return
			}
		}
		args, block := funcArgsAndBlock(n)
		a.markOpaque(args, target)
		if block != nil {
			childTarget := target
			if childTarget == nil && !nonTargetFuncs[n.Value] {
				childTarget = &targetDeps{}
			}
			a.checkUses(block, childTarget, inRestricted || n.Value == "declare_args" || n.Value == "set_defaults")
			if childTarget != target && childTarget.readDep {
				for _, c := range childTarget.written {
					c.invalid = true
				}
			}
		}
	default:
		a.markOpaque(n, target)
	}
}

func (a *bareDirAnalyzer) recordPlusDeps(n *Node, useLine int, target *targetDeps) bool {
	switch n.Type {
	case "IDENTIFIER":
		if target != nil && isDepAttr(n.Value) {
			target.readDep = true
		}
		a.recordUse(n.Value, useLine, nil, true, target)
		return true
	case "LIST":
		a.markOpaque(n, target)
		return true
	case "BINARY":
		return n.Value == "+" && len(n.Child) == 2 && a.recordPlusDeps(n.Child[0], useLine, target) && a.recordPlusDeps(n.Child[1], useLine, target)
	}
	return false
}

func (a *bareDirAnalyzer) recordUse(name string, useLine int, suffixes []string, hasDefault bool, target *targetDeps) {
	c := a.cands[name]
	if c == nil {
		return
	}
	if _, ok := a.fi.substitutable(name, useLine); !ok {
		c.invalid = true
		return
	}
	c.hasDefault = c.hasDefault || hasDefault
	c.suffixes = append(c.suffixes, suffixes...)
	if target != nil {
		target.written = append(target.written, c)
	}
}

func (a *bareDirAnalyzer) markOpaque(n *Node, target *targetDeps) {
	visitIdents(n, func(id string, inDefined bool) {
		if c := a.cands[id]; c != nil {
			c.invalid = true
		}
		if target != nil && !inDefined && isDepAttr(id) {
			target.readDep = true
		}
	}, func() { a.hasForward = true })
}

func definedIdent(n *Node) (string, bool) {
	if n.Value != "defined" {
		return "", false
	}
	args, block := funcArgsAndBlock(n)
	if args == nil || block != nil {
		return "", false
	}
	var arg *Node
	for _, c := range args.Child {
		if c.Type == "BLOCK_COMMENT" {
			continue
		}
		if arg != nil {
			return "", false
		}
		arg = c
	}
	if arg == nil || arg.Type != "IDENTIFIER" {
		return "", false
	}
	return arg.Value, true
}

func foreachParts(n *Node) (loopVar string, listExpr, block *Node, ok bool) {
	if n.Value != "foreach" {
		return "", nil, nil, false
	}
	args, block := funcArgsAndBlock(n)
	if args == nil || block == nil {
		return "", nil, nil, false
	}
	var items []*Node
	for _, c := range args.Child {
		if c.Type != "BLOCK_COMMENT" {
			items = append(items, c)
		}
	}
	if len(items) != 2 || items[0].Type != "IDENTIFIER" {
		return "", nil, nil, false
	}
	return items[0].Value, items[1], block, true
}

// analyzeLoopBody checks a `foreach` body for uses of `loopVar`, recording
// suffixes or default-target uses assigned/appended to a target's `deps`,
// `public_deps`, or `data_deps`. It returns true whenever no mention of
// `loopVar` is opaque, including when `loopVar` is never mentioned; callers
// must verify that at least one suffix or default-target use was recorded.
func analyzeLoopBody(n *Node, loopVar string, inTarget bool, suffixes *[]string, hasDefault *bool) bool {
	if n == nil || n.Type == "BLOCK_COMMENT" {
		return true
	}
	switch n.Type {
	case "BLOCK":
		for _, c := range n.Child {
			if !analyzeLoopBody(c, loopVar, inTarget, suffixes, hasDefault) {
				return false
			}
		}
		return true
	case "CONDITION":
		if len(n.Child) < 2 || mentionsIdent(n.Child[0], loopVar) {
			return false
		}
		for _, c := range n.Child[1:] {
			if !analyzeLoopBody(c, loopVar, inTarget, suffixes, hasDefault) {
				return false
			}
		}
		return true
	case "FUNCTION":
		if innerVar, listExpr, block, ok := foreachParts(n); ok {
			return innerVar != loopVar && !mentionsIdent(listExpr, loopVar) && analyzeLoopBody(block, loopVar, inTarget, suffixes, hasDefault)
		}
	case "BINARY":
		if (n.Value == "=" || n.Value == "+=") && len(n.Child) == 2 && inTarget && n.Child[0].Type == "IDENTIFIER" && isDepAttr(n.Child[0].Value) && n.Child[1].Type == "LIST" {
			for _, c := range n.Child[1].Child {
				if c.Type == "BLOCK_COMMENT" || !mentionsIdent(c, loopVar) {
					continue
				}
				isDef, suf, ok := extractLoopSuffix(c, loopVar)
				if !ok {
					return false
				}
				if isDef {
					*hasDefault = true
				} else {
					*suffixes = append(*suffixes, suf)
				}
			}
			return true
		}
	}
	return !mentionsIdent(n, loopVar)
}

func extractLoopSuffix(n *Node, loopVar string) (isDefault bool, suffix string, ok bool) {
	rest, found := strings.CutPrefix(renderString(n), "${"+loopVar+"}")
	if !found {
		return false, "", false
	}
	if i := strings.IndexByte(rest, '('); i >= 0 {
		if !strings.HasSuffix(rest, ")") || i+1 == len(rest)-1 || strings.ContainsAny(rest[i+1:len(rest)-1], "()") {
			return false, "", false
		}
		rest = rest[:i]
	}
	if rest == "" {
		return true, "", true
	}
	target, hasColon := strings.CutPrefix(rest, ":")
	return false, target, hasColon && target != "" && !strings.ContainsRune(target, ':') && labelChars.MatchString(target)
}

func mentionsIdent(n *Node, name string) bool {
	found := false
	visitIdents(n, func(id string, _ bool) { found = found || id == name }, func() { found = true })
	return found
}

func visitIdents(n *Node, fn func(string, bool), onForward func()) {
	if n == nil {
		return
	}
	switch n.Type {
	case "IDENTIFIER":
		fn(n.Value, false)
	case "ACCESSOR":
		fn(n.Value, false)
		if n.AccessorKind == "member" {
			return
		}
	case "LITERAL":
		if len(n.Value) >= 2 && n.Value[0] == '"' {
			s := n.Value[1 : len(n.Value)-1]
			for i := 0; i < len(s); {
				rel := strings.IndexByte(s[i:], '$')
				if rel < 0 {
					break
				}
				i += rel
				bs := 0
				for k := i - 1; k >= 0 && s[k] == '\\'; k-- {
					bs++
				}
				if bs%2 == 1 {
					i++
					continue
				}
				name, end := interpolationAt(s, i)
				if name != "" {
					fn(name, false)
				} else if i+1 < len(s) && s[i+1] == '{' {
					for _, tok := range identTokenRE.FindAllString(s[i+2:end], -1) {
						fn(tok, false)
					}
				}
				i = end
			}
		}
		return
	case "FUNCTION":
		if n.Value == "forward_variables_from" && onForward != nil {
			onForward()
		}
		if id, ok := definedIdent(n); ok {
			fn(id, true)
			return
		}
	}
	for _, c := range n.Child {
		visitIdents(c, fn, onForward)
	}
}
