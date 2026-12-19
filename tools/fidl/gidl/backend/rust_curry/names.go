// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package rust_curry

import (
	"fmt"
	"strings"
	"unicode"

	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgen"
)

// Mirrors `tools/fidl/fidlgen_curry/codegen/rust/Names.lean`.

var rustKeywords = map[string]bool{
	"as": true, "async": true, "await": true, "break": true, "const": true,
	"continue": true, "dyn": true, "else": true, "enum": true, "extern": true,
	"false": true, "fn": true, "for": true, "if": true, "impl": true,
	"in": true, "let": true, "loop": true, "match": true, "mod": true,
	"move": true, "mut": true, "pub": true, "ref": true, "return": true,
	"static": true, "struct": true, "trait": true, "true": true, "type": true,
	"unsafe": true, "use": true, "where": true, "while": true,
	// Reserved keywords (including Rust 2024 `gen`).
	"abstract": true, "become": true, "box": true, "do": true, "final": true,
	"macro": true, "override": true, "priv": true, "typeof": true,
	"unsized": true, "virtual": true, "yield": true, "try": true, "gen": true,
}

var nonRawRustKeywords = map[string]bool{
	"self": true, "Self": true, "super": true, "crate": true, "_": true,
}

var serverReservedFields = map[string]bool{
	"txid": true, "responder": true,
}

func shortName(q string) string {
	if idx := strings.LastIndexByte(q, '/'); idx >= 0 {
		return q[idx+1:]
	}
	return q
}

func splitWords(s string) []string {
	runes := []rune(s)
	const (
		prevSep = iota
		prevLowerOrDigit
		prevUpper
	)
	prev := prevSep
	var words []string
	var cur []rune
	finish := func() {
		if len(cur) > 0 {
			words = append(words, string(cur))
			cur = cur[:0]
		}
	}
	for i, c := range runes {
		if unicode.IsUpper(c) {
			nextIsLower := i+1 < len(runes) && unicode.IsLower(runes[i+1])
			if prev == prevLowerOrDigit || (prev == prevUpper && nextIsLower) {
				finish()
			}
			cur = append(cur, unicode.ToLower(c))
			prev = prevUpper
		} else if unicode.IsLetter(c) || unicode.IsDigit(c) {
			cur = append(cur, c)
			prev = prevLowerOrDigit
		} else {
			finish()
			prev = prevSep
		}
	}
	finish()
	return words
}

func toSnakeCase(s string) string {
	return strings.Join(splitWords(s), "_")
}

func toPascalCase(s string) string {
	words := splitWords(s)
	var b strings.Builder
	for _, w := range words {
		rs := []rune(w)
		if len(rs) == 0 {
			continue
		}
		b.WriteRune(unicode.ToUpper(rs[0]))
		b.WriteString(string(rs[1:]))
	}
	return b.String()
}

func toScreamingSnakeCase(s string) string {
	return strings.ToUpper(toSnakeCase(s))
}

func escapeIdent(s string, reserved map[string]bool, fallback, digitPrefix string) string {
	base := toSnakeCase(s)
	if base == "" {
		base = fallback
	}
	rs := []rune(base)
	if unicode.IsDigit(rs[0]) {
		base = digitPrefix + base
	}
	if nonRawRustKeywords[base] || (reserved != nil && reserved[base]) {
		return base + "_"
	}
	if rustKeywords[base] {
		return "r#" + base
	}
	return base
}

func fieldIdent(name string) string {
	return escapeIdent(name, nil, "field", "f_")
}

func serverFieldIdent(name string) string {
	return escapeIdent(name, serverReservedFields, "field", "f_")
}

func typeIdent(name string) string {
	p := toPascalCase(shortName(name))
	if p == "" {
		p = "T"
	}
	rs := []rune(p)
	if unicode.IsDigit(rs[0]) {
		p = "T" + p
	}
	if nonRawRustKeywords[p] {
		return p + "_"
	}
	if rustKeywords[p] {
		return "r#" + p
	}
	return p
}

func variantIdent(name string) string {
	p := toPascalCase(name)
	if p == "" {
		p = "Variant"
	}
	rs := []rune(p)
	if unicode.IsDigit(rs[0]) {
		p = "V" + p
	}
	if nonRawRustKeywords[p] {
		return p + "_"
	}
	if rustKeywords[p] {
		return "r#" + p
	}
	return p
}

func unknownVariantName(u *fidlgen.Union) string {
	for _, m := range u.Members {
		if variantIdent(string(m.Name)) == "Unknown" {
			return "UnknownOrdinal"
		}
	}
	return "Unknown"
}

func methodIdent(name string) string {
	return escapeIdent(name, nil, "ident", "f_")
}

var syncProxyReservedMethods = map[string]bool{
	"new": true, "into_channel": true, "channel": true,
}

func syncMethodIdent(name string) string {
	return escapeIdent(name, syncProxyReservedMethods, "call", "f_")
}

func ordinalConstName(methodName string) string {
	return "CONFORMANCE_" + toScreamingSnakeCase(methodName) + "_ORDINAL"
}

func compoundVecTypeName(rsName string, elemNullable bool) string {
	if elemNullable {
		return "Opt" + rsName + "Vec"
	}
	return rsName + "Vec"
}

type handleKind struct {
	tag      string // channel, event, eventpair, vmo, port, stream, iob, generic, clientEnd, serverEnd
	markerRs string
}

func (hk handleKind) vecBase() string {
	switch hk.tag {
	case "channel":
		return "Channel"
	case "event":
		return "Event"
	case "eventpair":
		return "EventPair"
	case "vmo":
		return "Vmo"
	case "port":
		return "Port"
	case "stream":
		return "Stream"
	case "iob":
		return "Iob"
	case "generic":
		return "Handle"
	case "clientEnd":
		return "ClientEnd" + hk.markerRs
	case "serverEnd":
		return "ServerEnd" + hk.markerRs
	default:
		return "Handle"
	}
}

func (hk handleKind) vecTypeName(elemNullable bool) string {
	if elemNullable {
		return "Opt" + hk.vecBase() + "Vec"
	}
	return hk.vecBase() + "Vec"
}

func (hk handleKind) arrayVecTypeName(elemNullable bool, count int) string {
	if elemNullable {
		return fmt.Sprintf("Opt%sArray%dVec", hk.vecBase(), count)
	}
	return fmt.Sprintf("%sArray%dVec", hk.vecBase(), count)
}

func (hk handleKind) isOptWhenNullable() bool {
	return hk.tag != "generic"
}

func (hk handleKind) rustNonNullType(crate string) string {
	switch hk.tag {
	case "channel":
		return "vx_zx::Channel"
	case "event":
		return "vx_zx::Event"
	case "eventpair":
		return "vx_zx::EventPair"
	case "vmo":
		return "vx_zx::Vmo"
	case "port":
		return "vx_zx::Port"
	case "stream":
		return "vx_zx::Stream"
	case "iob":
		return "vx_zx::Iob"
	case "generic":
		return "vx_zx::Handle"
	case "clientEnd":
		return fmt.Sprintf("vx_fidl::endpoints::ClientEnd<%s::%s>", crate, hk.markerRs)
	case "serverEnd":
		return fmt.Sprintf("vx_fidl::endpoints::ServerEnd<%s::%s>", crate, hk.markerRs)
	default:
		return "vx_zx::Handle"
	}
}

func (hk handleKind) rustType(crate string, nullable bool) string {
	if hk.tag == "generic" && nullable {
		return "vx_zx::NullableHandle"
	}
	base := hk.rustNonNullType(crate)
	if nullable {
		return "Option<" + base + ">"
	}
	return base
}

type nameRegistry struct {
	used map[string]int
}

func newNameRegistry() *nameRegistry {
	return &nameRegistry{used: make(map[string]int)}
}

func (r *nameRegistry) alloc(prefix, gidlName string) string {
	base := prefix + "_" + toSnakeCase(gidlName)
	if base == prefix+"_" {
		base = prefix + "_unnamed"
	}
	n := r.used[base]
	r.used[base] = n + 1
	if n == 0 {
		return base
	}
	return fmt.Sprintf("%s_%d", base, n+1)
}
