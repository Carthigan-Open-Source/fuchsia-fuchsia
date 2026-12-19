// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package rust_curry

import (
	"fmt"
	"sort"

	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgen"
)

const (
	irAnalysisFuel       = 32
	maxCodingTableInline = 65535
	maxChannelMsgBytes   = 65536
	maxStackReqBytes     = 128
	zxEndpointObjType    = 4
	zxEndpointRights     = 0x0000f00e
	zxRightSameRights    = 0x80000000
	zxDefaultChanRights  = 0x0000f00e
	zxDefaultEventRights = 0x0000d003
	bindingsCrate        = "bindings"
	persistCrate         = "persist"
	utilCrate            = "util"
)

func al8(n int) int {
	return (n + 7) &^ 7
}

func maxMsgBytesOfShape(sh fidlgen.TypeShape) int {
	if sh.MaxOutOfLine < maxChannelMsgBytes {
		total := 16 + al8(sh.InlineSize) + al8(sh.MaxOutOfLine)
		if total <= maxChannelMsgBytes {
			return total
		}
	}
	return maxChannelMsgBytes
}

func primRustName(sub fidlgen.PrimitiveSubtype) (string, int, bool) {
	switch sub {
	case fidlgen.Bool:
		return "bool", 1, true
	case fidlgen.Int8:
		return "i8", 1, true
	case fidlgen.Uint8:
		return "u8", 1, true
	case fidlgen.Int16:
		return "i16", 2, true
	case fidlgen.Uint16:
		return "u16", 2, true
	case fidlgen.Int32:
		return "i32", 4, true
	case fidlgen.Uint32:
		return "u32", 4, true
	case fidlgen.Int64:
		return "i64", 8, true
	case fidlgen.Uint64:
		return "u64", 8, true
	case fidlgen.Float32:
		return "f32", 4, true
	case fidlgen.Float64:
		return "f64", 8, true
	default:
		return "", 0, false
	}
}

func resolveDefaultRights(objType, rights uint32) uint32 {
	if rights != zxRightSameRights {
		return rights
	}
	switch objType {
	case 4:
		return zxDefaultChanRights
	case 5:
		return zxDefaultEventRights
	default:
		return rights
	}
}

func classifyHandleSubtype(sub fidlgen.HandleSubtype, objType uint32) handleKind {
	switch {
	case sub == fidlgen.HandleSubtypeChannel || objType == 4:
		return handleKind{tag: "channel"}
	case sub == fidlgen.HandleSubtypeEvent || objType == 5:
		return handleKind{tag: "event"}
	case sub == fidlgen.HandleSubtypeEventpair || objType == 16:
		return handleKind{tag: "eventpair"}
	case sub == fidlgen.HandleSubtypeVmo || objType == 3:
		return handleKind{tag: "vmo"}
	case sub == fidlgen.HandleSubtypePort || objType == 6:
		return handleKind{tag: "port"}
	case sub == fidlgen.HandleSubtypeStream || objType == 31:
		return handleKind{tag: "stream"}
	case sub == fidlgen.HandleSubtypeIob || objType == 33:
		return handleKind{tag: "iob"}
	default:
		return handleKind{tag: "generic"}
	}
}

type schemaCtx struct {
	fidl fidlgen.Root

	structsByFQ   map[string]*fidlgen.Struct
	tablesByFQ    map[string]*fidlgen.Table
	unionsByFQ    map[string]*fidlgen.Union
	enumsByFQ     map[string]*fidlgen.Enum
	bitsByFQ      map[string]*fidlgen.Bits
	protocolsByFQ map[string]*fidlgen.Protocol

	structsByShort map[string]*fidlgen.Struct
	tablesByShort  map[string]*fidlgen.Table
	unionsByShort  map[string]*fidlgen.Union

	oversized       map[string]bool
	cyclic          map[string]bool
	wrappers        map[string]bool // with synthetic Conformance protocol
	persistWrappers map[string]bool // raw IR (no synthetic protocol)
	decodeOnlyDecls map[string]bool // tables & non-result unions with Check<T>
	structMethods   map[string]bool // structs (incl. empty) with Check/On<wrap>
}

func newSchemaCtx(fidl fidlgen.Root) *schemaCtx {
	c := &schemaCtx{
		fidl:            fidl,
		structsByFQ:     make(map[string]*fidlgen.Struct, len(fidl.Structs)),
		tablesByFQ:      make(map[string]*fidlgen.Table, len(fidl.Tables)),
		unionsByFQ:      make(map[string]*fidlgen.Union, len(fidl.Unions)),
		enumsByFQ:       make(map[string]*fidlgen.Enum, len(fidl.Enums)),
		bitsByFQ:        make(map[string]*fidlgen.Bits, len(fidl.Bits)),
		protocolsByFQ:   make(map[string]*fidlgen.Protocol, len(fidl.Protocols)),
		structsByShort:  make(map[string]*fidlgen.Struct, len(fidl.Structs)),
		tablesByShort:   make(map[string]*fidlgen.Table, len(fidl.Tables)),
		unionsByShort:   make(map[string]*fidlgen.Union, len(fidl.Unions)),
		oversized:       make(map[string]bool),
		cyclic:          make(map[string]bool),
		wrappers:        make(map[string]bool),
		persistWrappers: make(map[string]bool),
		decodeOnlyDecls: make(map[string]bool),
		structMethods:   make(map[string]bool),
	}
	for i := range fidl.Structs {
		s := &fidl.Structs[i]
		fq := string(s.Name)
		c.structsByFQ[fq] = s
		c.structsByShort[shortName(fq)] = s
	}
	for i := range fidl.Tables {
		t := &fidl.Tables[i]
		fq := string(t.Name)
		c.tablesByFQ[fq] = t
		c.tablesByShort[shortName(fq)] = t
	}
	for i := range fidl.Unions {
		u := &fidl.Unions[i]
		fq := string(u.Name)
		c.unionsByFQ[fq] = u
		c.unionsByShort[shortName(fq)] = u
	}
	for i := range fidl.Enums {
		e := &fidl.Enums[i]
		c.enumsByFQ[string(e.Name)] = e
	}
	for i := range fidl.Bits {
		b := &fidl.Bits[i]
		c.bitsByFQ[string(b.Name)] = b
	}
	for i := range fidl.Protocols {
		p := &fidl.Protocols[i]
		c.protocolsByFQ[string(p.Name)] = p
	}
	c.computeOversized()
	c.computeCyclic()
	c.computeInjectedMethods()
	c.persistWrappers = c.computePayloadWrappers(false)
	c.wrappers = c.computePayloadWrappers(true)
	return c
}

func (c *schemaCtx) computeOversized() {
	var typeOver func(t fidlgen.Type, seen map[string]bool) bool
	var declOver func(fq string, seen map[string]bool) bool

	typeOver = func(t fidlgen.Type, seen map[string]bool) bool {
		if t.TypeShapeV2.InlineSize > maxCodingTableInline {
			return true
		}
		if t.Kind == fidlgen.ArrayType || t.Kind == fidlgen.VectorType {
			return typeOver(*t.ElementType, seen)
		}
		if t.Kind == fidlgen.IdentifierType {
			id := string(t.Identifier)
			if !seen[id] {
				next := make(map[string]bool, len(seen)+1)
				for k, v := range seen {
					next[k] = v
				}
				next[id] = true
				return declOver(id, next)
			}
		}
		return false
	}
	declOver = func(fq string, seen map[string]bool) bool {
		if s := c.structsByFQ[fq]; s != nil {
			if s.TypeShapeV2.InlineSize > maxCodingTableInline {
				return true
			}
			for _, m := range s.Members {
				if typeOver(m.Type, seen) {
					return true
				}
			}
		} else if t := c.tablesByFQ[fq]; t != nil {
			if t.TypeShapeV2.InlineSize > maxCodingTableInline {
				return true
			}
			for _, m := range t.Members {
				if typeOver(m.Type, seen) {
					return true
				}
			}
		} else if u := c.unionsByFQ[fq]; u != nil {
			if u.TypeShapeV2.InlineSize > maxCodingTableInline {
				return true
			}
			for _, m := range u.Members {
				if typeOver(m.Type, seen) {
					return true
				}
			}
		}
		return false
	}
	for fq := range c.structsByFQ {
		if declOver(fq, map[string]bool{fq: true}) {
			c.oversized[fq] = true
		}
	}
	for fq := range c.tablesByFQ {
		if declOver(fq, map[string]bool{fq: true}) {
			c.oversized[fq] = true
		}
	}
	for fq := range c.unionsByFQ {
		if declOver(fq, map[string]bool{fq: true}) {
			c.oversized[fq] = true
		}
	}
}

func irTypeRefs(t fidlgen.Type) []string {
	switch t.Kind {
	case fidlgen.IdentifierType:
		return []string{string(t.Identifier)}
	case fidlgen.ArrayType, fidlgen.VectorType:
		return irTypeRefs(*t.ElementType)
	default:
		return nil
	}
}

func irEnvelopeDecodeRefs(t fidlgen.Type) []string {
	switch t.Kind {
	case fidlgen.IdentifierType:
		return []string{string(t.Identifier)}
	case fidlgen.ArrayType:
		return irTypeRefs(*t.ElementType)
	case fidlgen.VectorType:
		if t.Nullable {
			return irTypeRefs(*t.ElementType)
		}
		return nil
	default:
		return nil
	}
}

func (c *schemaCtx) computeCyclic() {
	step := func(fq string) []string {
		var out []string
		if s := c.structsByFQ[fq]; s != nil {
			for _, m := range s.Members {
				out = append(out, irTypeRefs(m.Type)...)
			}
		} else if t := c.tablesByFQ[fq]; t != nil {
			for _, m := range t.Members {
				out = append(out, irEnvelopeDecodeRefs(m.Type)...)
			}
		} else if u := c.unionsByFQ[fq]; u != nil {
			for _, m := range u.Members {
				out = append(out, irEnvelopeDecodeRefs(m.Type)...)
			}
		}
		return out
	}
	check := func(target string) bool {
		frontier := step(target)
		visited := make(map[string]bool, len(frontier))
		for _, n := range frontier {
			if n == target {
				return true
			}
			visited[n] = true
		}
		for len(frontier) > 0 {
			var next []string
			for _, cur := range frontier {
				for _, ref := range step(cur) {
					if ref == target {
						return true
					}
					if !visited[ref] {
						visited[ref] = true
						next = append(next, ref)
					}
				}
			}
			frontier = next
		}
		return false
	}
	for fq := range c.structsByFQ {
		if check(fq) {
			c.cyclic[fq] = true
		}
	}
	for fq := range c.tablesByFQ {
		if check(fq) {
			c.cyclic[fq] = true
		}
	}
	for fq := range c.unionsByFQ {
		if check(fq) {
			c.cyclic[fq] = true
		}
	}
}

func (c *schemaCtx) computeInjectedMethods() {
	for fq, s := range c.structsByFQ {
		if c.oversized[fq] || s.IsEmptySuccessStruct {
			continue
		}
		c.structMethods[shortName(fq)] = true
	}
	for fq := range c.tablesByFQ {
		if c.oversized[fq] || c.cyclic[fq] {
			continue
		}
		c.decodeOnlyDecls[shortName(fq)] = true
	}
	for fq, u := range c.unionsByFQ {
		if c.oversized[fq] || c.cyclic[fq] || u.IsResult {
			continue
		}
		if len(u.Members) == 0 && u.IsStrict() {
			continue
		}
		c.decodeOnlyDecls[shortName(fq)] = true
	}
}

func (c *schemaCtx) computePayloadWrappers(withSynthetic bool) map[string]bool {
	fromMethods := make(map[string]bool)
	for _, p := range c.fidl.Protocols {
		for _, m := range p.Methods {
			if m.RequestPayload != nil && m.RequestPayload.Kind == fidlgen.IdentifierType {
				fromMethods[string(m.RequestPayload.Identifier)] = true
			}
			if m.ResponsePayload != nil && m.ResponsePayload.Kind == fidlgen.IdentifierType {
				fromMethods[string(m.ResponsePayload.Identifier)] = true
			}
		}
	}
	nestedRefs := make(map[string]bool)
	for fq, s := range c.structsByFQ {
		for _, m := range s.Members {
			for _, r := range irTypeRefs(m.Type) {
				if r != fq {
					nestedRefs[r] = true
				}
			}
		}
	}
	for fq, t := range c.tablesByFQ {
		for _, m := range t.Members {
			for _, r := range irTypeRefs(m.Type) {
				if r != fq {
					nestedRefs[r] = true
				}
			}
		}
	}
	fromResults := make(map[string]bool)
	for fq, u := range c.unionsByFQ {
		for _, m := range u.Members {
			if u.IsResult && m.Ordinal == 1 {
				if m.Type.Kind == fidlgen.IdentifierType {
					fromResults[string(m.Type.Identifier)] = true
				} else {
					for _, r := range irTypeRefs(m.Type) {
						if r != fq {
							nestedRefs[r] = true
						}
					}
				}
			} else {
				for _, r := range irTypeRefs(m.Type) {
					if r != fq {
						nestedRefs[r] = true
					}
				}
			}
		}
	}
	if withSynthetic {
		for fq, s := range c.structsByFQ {
			if c.oversized[fq] || s.IsEmptySuccessStruct {
				continue
			}
			if len(s.Members) == 0 {
				// GidlWrap<Empty> references the empty struct as a nested field, and
				// GidlWrap<Empty> itself is a method payload wrapper.
				nestedRefs[fq] = true
			} else {
				fromMethods[fq] = true
			}
		}
		for fq := range c.tablesByFQ {
			if !c.oversized[fq] && !c.cyclic[fq] {
				fromMethods[fq] = true
			}
		}
		for fq, u := range c.unionsByFQ {
			if !c.oversized[fq] && !c.cyclic[fq] && !u.IsResult && (len(u.Members) > 0 || !u.IsStrict()) {
				fromMethods[fq] = true
			}
		}
	}
	structHasTable := func(s *fidlgen.Struct) bool {
		for _, m := range s.Members {
			if m.Type.Kind == fidlgen.IdentifierType && c.tablesByFQ[string(m.Type.Identifier)] != nil {
				return true
			}
		}
		return false
	}
	out := make(map[string]bool)
	for fq := range fromMethods {
		if s := c.structsByFQ[fq]; s != nil {
			if s.IsAnonymous() || !nestedRefs[fq] || (fromResults[fq] && structHasTable(s)) {
				out[fq] = true
			}
		} else if u := c.unionsByFQ[fq]; u != nil {
			if u.IsResult {
				out[fq] = true
			}
		} else if c.tablesByFQ[fq] == nil && c.enumsByFQ[fq] == nil && c.bitsByFQ[fq] == nil {
			if !nestedRefs[fq] {
				out[fq] = true
			}
		}
	}
	for fq := range fromResults {
		if s := c.structsByFQ[fq]; s != nil {
			if s.IsAnonymous() || !nestedRefs[fq] || structHasTable(s) {
				out[fq] = true
			}
		} else if u := c.unionsByFQ[fq]; u != nil && u.IsResult {
			out[fq] = true
		}
	}
	return out
}

func (c *schemaCtx) isEmittableStruct(cyclic, wrappers map[string]bool, s *fidlgen.Struct) bool {
	fq := string(s.Name)
	return !s.IsAnonymous() && !s.IsEmptySuccessStruct && !wrappers[fq] && !cyclic[fq]
}

func (c *schemaCtx) isEmittableTable(cyclic map[string]bool, t *fidlgen.Table) bool {
	return !cyclic[string(t.Name)]
}

func (c *schemaCtx) isEmittableUnion(cyclic map[string]bool, u *fidlgen.Union) bool {
	return !u.IsResult && (len(u.Members) > 0 || !u.IsStrict()) && !cyclic[string(u.Name)]
}

func (c *schemaCtx) classifyEndpoint(role fidlgen.EndpointRole, protoFQ string) handleKind {
	if c.protocolsByFQ[protoFQ] != nil {
		marker := typeIdent(protoFQ) + "Marker"
		if role == fidlgen.ServerRole {
			return handleKind{tag: "serverEnd", markerRs: marker}
		}
		return handleKind{tag: "clientEnd", markerRs: marker}
	}
	return handleKind{tag: "channel"}
}

func (c *schemaCtx) classifyHandleElem(t fidlgen.Type) (hk handleKind, nullable bool, objType, rights uint32, ok bool) {
	switch t.Kind {
	case fidlgen.HandleType:
		return classifyHandleSubtype(t.HandleSubtype, t.ObjType), t.Nullable, t.ObjType, uint32(t.HandleRights), true
	case fidlgen.EndpointType:
		return c.classifyEndpoint(t.Role, string(t.Protocol)), t.Nullable, zxEndpointObjType, zxEndpointRights, true
	case fidlgen.IdentifierType:
		if c.protocolsByFQ[string(t.Identifier)] != nil {
			return c.classifyEndpoint(fidlgen.ClientRole, string(t.Identifier)), t.Nullable, zxEndpointObjType, zxEndpointRights, true
		}
	}
	return handleKind{}, false, 0, 0, false
}

func (c *schemaCtx) classifyHandleArrayElem(t fidlgen.Type) (hk handleKind, nullable bool, objType, rights uint32, count int, ok bool) {
	if t.Kind != fidlgen.ArrayType || t.ElementCount == nil {
		return handleKind{}, false, 0, 0, 0, false
	}
	n := *t.ElementCount
	if n < 1 || n > 16 {
		return handleKind{}, false, 0, 0, 0, false
	}
	hk, nullable, objType, rights, ok = c.classifyHandleElem(*t.ElementType)
	return hk, nullable, objType, rights, n, ok
}

func (c *schemaCtx) irTypeBorrows(cyclic, wrappers map[string]bool, fuel int, t fidlgen.Type) bool {
	if fuel <= 0 {
		return true
	}
	switch t.Kind {
	case fidlgen.PrimitiveType, fidlgen.HandleType, fidlgen.EndpointType:
		return false
	case fidlgen.InternalType:
		return t.InternalSubtype != fidlgen.FrameworkErr
	case fidlgen.StringType, fidlgen.VectorType:
		return true
	case fidlgen.ArrayType:
		n := *t.ElementCount
		if t.ElementType.Kind == fidlgen.PrimitiveType && t.ElementType.PrimitiveSubtype == fidlgen.Uint8 {
			return n > 32
		}
		return n > 16 || c.irTypeBorrows(cyclic, wrappers, fuel-1, *t.ElementType)
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if cyclic[fq] {
			return true
		}
		if e := c.enumsByFQ[fq]; e != nil {
			return t.Nullable || len(e.Members) == 0
		}
		if c.bitsByFQ[fq] != nil {
			return t.Nullable
		}
		if c.protocolsByFQ[fq] != nil {
			return false
		}
		if s := c.structsByFQ[fq]; s != nil {
			if c.isEmittableStruct(cyclic, wrappers, s) {
				for _, m := range s.Members {
					if c.irTypeBorrows(cyclic, wrappers, fuel-1, m.Type) {
						return true
					}
				}
				return false
			}
			return true
		}
		if tb := c.tablesByFQ[fq]; tb != nil {
			if !t.Nullable && c.isEmittableTable(cyclic, tb) {
				for _, m := range tb.Members {
					if c.irTypeBorrows(cyclic, wrappers, fuel-1, m.Type) {
						return true
					}
				}
				return false
			}
			return true
		}
		if u := c.unionsByFQ[fq]; u != nil {
			if c.isEmittableUnion(cyclic, u) {
				for _, m := range u.Members {
					if c.irTypeBorrows(cyclic, wrappers, fuel-1, m.Type) {
						return true
					}
				}
				return false
			}
			return true
		}
		return true
	default:
		return true
	}
}

func (c *schemaCtx) irTypeHasOol(fuel int, t fidlgen.Type) bool {
	if fuel <= 0 {
		return true
	}
	if t.TypeShapeV2.MaxOutOfLine > 0 {
		return true
	}
	switch t.Kind {
	case fidlgen.StringType, fidlgen.VectorType:
		return true
	case fidlgen.PrimitiveType, fidlgen.HandleType, fidlgen.EndpointType, fidlgen.InternalType:
		return false
	case fidlgen.ArrayType:
		return c.irTypeHasOol(fuel-1, *t.ElementType)
	case fidlgen.IdentifierType:
		if t.Nullable {
			return true
		}
		fq := string(t.Identifier)
		if c.tablesByFQ[fq] != nil || c.unionsByFQ[fq] != nil {
			return true
		}
		if s := c.structsByFQ[fq]; s != nil {
			for _, m := range s.Members {
				if c.irTypeHasOol(fuel-1, m.Type) {
					return true
				}
			}
		}
		return false
	default:
		return false
	}
}

func (c *schemaCtx) irTypeHasHandles(fuel int, t fidlgen.Type) bool {
	if fuel <= 0 {
		return t.TypeShapeV2.MaxHandles > 0
	}
	if t.TypeShapeV2.MaxHandles > 0 {
		return true
	}
	switch t.Kind {
	case fidlgen.HandleType, fidlgen.EndpointType:
		return true
	case fidlgen.ArrayType, fidlgen.VectorType:
		return c.irTypeHasHandles(fuel-1, *t.ElementType)
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if c.protocolsByFQ[fq] != nil {
			return true
		}
		if s := c.structsByFQ[fq]; s != nil {
			if s.IsResourceType() || s.TypeShapeV2.MaxHandles > 0 {
				return true
			}
			for _, m := range s.Members {
				if c.irTypeHasHandles(fuel-1, m.Type) {
					return true
				}
			}
		} else if tb := c.tablesByFQ[fq]; tb != nil {
			if tb.IsResourceType() || tb.TypeShapeV2.MaxHandles > 0 {
				return true
			}
			for _, m := range tb.Members {
				if c.irTypeHasHandles(fuel-1, m.Type) {
					return true
				}
			}
		} else if u := c.unionsByFQ[fq]; u != nil {
			if u.IsResourceType() || u.TypeShapeV2.MaxHandles > 0 {
				return true
			}
			for _, m := range u.Members {
				if c.irTypeHasHandles(fuel-1, m.Type) {
					return true
				}
			}
		}
		return false
	default:
		return false
	}
}

func (c *schemaCtx) wrapShort(short string) string {
	if s := c.structsByShort[short]; s != nil && len(s.Members) == 0 {
		return "GidlWrap" + short
	}
	return short
}

func (c *schemaCtx) isEmptyStructShort(short string) bool {
	s := c.structsByShort[short]
	return s != nil && len(s.Members) == 0
}

// syntheticStruct returns the payload struct for `Check<wrapShort>` / `On<wrapShort>`.
func (c *schemaCtx) payloadStruct(short string) *fidlgen.Struct {
	s := c.structsByShort[short]
	if s == nil {
		return nil
	}
	if len(s.Members) > 0 {
		return s
	}
	return &fidlgen.Struct{
		IsEmptySuccessStruct: false,
		TypeShapeV2:          s.TypeShapeV2,
		Members: []fidlgen.StructMember{
			{
				Type: fidlgen.Type{
					Kind:        fidlgen.IdentifierType,
					Identifier:  s.Name,
					Nullable:    false,
					TypeShapeV2: s.TypeShapeV2,
				},
			},
		},
	}
}

// ---- Server facet classification (mirrors Server/Plan.lean) ----

type srvKind int

const (
	srvPrim srvKind = iota
	srvEnum
	srvBits
	srvHandle
	srvString
	srvBytes
	srvBoolVec
	srvScalarVec
	srvStringVec
	srvHandleVec
	srvCompoundVec
	srvByteArray
	srvArray
	srvStruct
	srvBox
	srvTable
	srvUnion
	srvRaw
)

type serverType struct {
	kind           srvKind
	irType         fidlgen.Type
	primSub        fidlgen.PrimitiveSubtype
	rsName         string // type name (for enum/bits/struct/box/table/union/compoundVec elem)
	declFQ         string
	strict         bool
	nullable       bool
	elemNullable   bool
	hk             handleKind
	objType        uint32
	rights         uint32
	arrayLen       int  // for handleVec of array, byteArray, array
	borrowed       bool // byteArray len > 32, or borrows
	hasOol         bool
	hasHandles     bool
	opaqueOol      bool
	rawHandles     bool
	encodable      bool
	elem           *serverType // for srvArray
	elemIRType     fidlgen.Type
	elemIsEnum     bool
	elemIsBits     bool
	elemPrimSub    fidlgen.PrimitiveSubtype
	elemBorrows    bool
	elemHasHandles bool
	inlineSize     int
}

func (st serverType) consumesOol() bool {
	if st.kind == srvRaw {
		return false
	}
	return st.hasOol
}

func (c *schemaCtx) classifyServer(t fidlgen.Type) serverType {
	return c.classifyServerFuel(irAnalysisFuel, t)
}

func (c *schemaCtx) classifyServerFuel(fuel int, t fidlgen.Type) serverType {
	mkRaw := func(hasOol, hasH bool) serverType {
		return serverType{
			kind:       srvRaw,
			irType:     t,
			inlineSize: t.TypeShapeV2.InlineSize,
			borrowed:   true,
			hasOol:     hasOol,
			hasHandles: hasH,
			opaqueOol:  hasOol,
			rawHandles: hasH,
			encodable:  false,
		}
	}
	if fuel <= 0 {
		return mkRaw(t.TypeShapeV2.MaxOutOfLine > 0, t.TypeShapeV2.MaxHandles > 0)
	}
	switch t.Kind {
	case fidlgen.PrimitiveType:
		_, sz, _ := primRustName(t.PrimitiveSubtype)
		return serverType{kind: srvPrim, irType: t, primSub: t.PrimitiveSubtype, inlineSize: sz, encodable: true}
	case fidlgen.InternalType:
		if t.InternalSubtype == fidlgen.FrameworkErr {
			return serverType{kind: srvPrim, irType: t, primSub: fidlgen.Int32, inlineSize: 4, encodable: true}
		}
		return mkRaw(false, false)
	case fidlgen.StringType:
		return serverType{kind: srvString, irType: t, nullable: t.Nullable, borrowed: true, hasOol: true, inlineSize: 16, encodable: true}
	case fidlgen.HandleType:
		return serverType{
			kind: srvHandle, irType: t, hk: classifyHandleSubtype(t.HandleSubtype, t.ObjType),
			nullable: t.Nullable, objType: t.ObjType, rights: uint32(t.HandleRights),
			hasHandles: true, inlineSize: 4, encodable: true,
		}
	case fidlgen.EndpointType:
		return serverType{
			kind: srvHandle, irType: t, hk: c.classifyEndpoint(t.Role, string(t.Protocol)),
			nullable: t.Nullable, objType: zxEndpointObjType, rights: zxEndpointRights,
			hasHandles: true, inlineSize: 4, encodable: true,
		}
	case fidlgen.ArrayType:
		n := *t.ElementCount
		if t.ElementType.Kind == fidlgen.PrimitiveType && t.ElementType.PrimitiveSubtype == fidlgen.Uint8 {
			return serverType{
				kind: srvByteArray, irType: t, arrayLen: n, borrowed: n > 32,
				inlineSize: n, encodable: true,
			}
		}
		if n <= 16 {
			ect := c.classifyServerFuel(fuel-1, *t.ElementType)
			if ect.kind == srvRaw {
				return mkRaw(t.TypeShapeV2.MaxOutOfLine > 0, t.TypeShapeV2.MaxHandles > 0 || c.irTypeHasHandles(fuel-1, *t.ElementType))
			}
			return serverType{
				kind: srvArray, irType: t, elem: &ect, arrayLen: n,
				borrowed: ect.borrowed, hasOol: ect.hasOol, hasHandles: ect.hasHandles,
				opaqueOol: ect.opaqueOol, rawHandles: ect.rawHandles, encodable: ect.encodable,
				inlineSize: ect.inlineSize * n,
			}
		}
		return mkRaw(t.TypeShapeV2.MaxOutOfLine > 0, t.TypeShapeV2.MaxHandles > 0 || c.irTypeHasHandles(fuel-1, *t.ElementType))
	case fidlgen.VectorType:
		el := *t.ElementType
		switch el.Kind {
		case fidlgen.PrimitiveType:
			if el.PrimitiveSubtype == fidlgen.Uint8 {
				return serverType{kind: srvBytes, irType: t, nullable: t.Nullable, borrowed: true, hasOol: true, inlineSize: 16, encodable: true}
			}
			if el.PrimitiveSubtype == fidlgen.Bool {
				return serverType{kind: srvBoolVec, irType: t, nullable: t.Nullable, borrowed: true, hasOol: true, inlineSize: 16, encodable: true}
			}
			return serverType{kind: srvScalarVec, irType: t, elemPrimSub: el.PrimitiveSubtype, elemIRType: el, nullable: t.Nullable, borrowed: true, hasOol: true, inlineSize: 16, encodable: true}
		case fidlgen.StringType:
			return serverType{kind: srvStringVec, irType: t, elemNullable: el.Nullable, nullable: t.Nullable, borrowed: true, hasOol: true, inlineSize: 16, encodable: true}
		case fidlgen.HandleType:
			return serverType{
				kind: srvHandleVec, irType: t, hk: classifyHandleSubtype(el.HandleSubtype, el.ObjType),
				elemNullable: el.Nullable, objType: el.ObjType, rights: uint32(el.HandleRights),
				nullable: t.Nullable, borrowed: true, hasOol: true, hasHandles: true, inlineSize: 16, encodable: true,
			}
		case fidlgen.EndpointType:
			return serverType{
				kind: srvHandleVec, irType: t, hk: c.classifyEndpoint(el.Role, string(el.Protocol)),
				elemNullable: el.Nullable, objType: zxEndpointObjType, rights: zxEndpointRights,
				nullable: t.Nullable, borrowed: true, hasOol: true, hasHandles: true, inlineSize: 16, encodable: true,
			}
		case fidlgen.ArrayType:
			if hk, en, obj, r, cnt, ok := c.classifyHandleArrayElem(el); ok {
				return serverType{
					kind: srvHandleVec, irType: t, hk: hk, elemNullable: en, objType: obj, rights: r,
					arrayLen: cnt, nullable: t.Nullable, borrowed: true, hasOol: true, hasHandles: true, inlineSize: 16, encodable: true,
				}
			}
			return mkRaw(true, t.TypeShapeV2.MaxHandles > 0 || c.irTypeHasHandles(fuel-1, el))
		case fidlgen.IdentifierType:
			fq := string(el.Identifier)
			if e := c.enumsByFQ[fq]; e != nil {
				if el.Nullable || len(e.Members) == 0 {
					return mkRaw(true, t.TypeShapeV2.MaxHandles > 0)
				}
				return serverType{kind: srvScalarVec, irType: t, rsName: typeIdent(fq), declFQ: fq, elemIsEnum: true, elemIRType: el, nullable: t.Nullable, borrowed: true, hasOol: true, inlineSize: 16, encodable: true}
			}
			if c.bitsByFQ[fq] != nil {
				if el.Nullable {
					return mkRaw(true, t.TypeShapeV2.MaxHandles > 0)
				}
				return serverType{kind: srvScalarVec, irType: t, rsName: typeIdent(fq), declFQ: fq, elemIsBits: true, elemIRType: el, nullable: t.Nullable, borrowed: true, hasOol: true, inlineSize: 16, encodable: true}
			}
			if c.protocolsByFQ[fq] != nil {
				return serverType{
					kind: srvHandleVec, irType: t, hk: c.classifyEndpoint(fidlgen.ClientRole, fq),
					elemNullable: el.Nullable, objType: zxEndpointObjType, rights: zxEndpointRights,
					nullable: t.Nullable, borrowed: true, hasOol: true, hasHandles: true, inlineSize: 16, encodable: true,
				}
			}
			if s := c.structsByFQ[fq]; s != nil {
				if c.isEmittableStruct(c.cyclic, c.wrappers, s) {
					b, h, opOol, rawH, enc := false, s.IsResourceType() || s.TypeShapeV2.MaxHandles > 0, false, false, true
					for _, m := range s.Members {
						if c.irTypeBorrows(c.cyclic, c.wrappers, fuel-1, m.Type) {
							b = true
						}
						if c.irTypeHasHandles(fuel-1, m.Type) {
							h = true
						}
						mc := c.classifyServerFuel(fuel-1, m.Type)
						opOol = opOol || mc.opaqueOol
						rawH = rawH || mc.rawHandles
						enc = enc && mc.encodable
					}
					return serverType{
						kind: srvCompoundVec, irType: t, rsName: typeIdent(fq), declFQ: fq,
						elemIRType: el, elemNullable: el.Nullable, elemBorrows: b, elemHasHandles: h,
						nullable: t.Nullable, borrowed: true, hasOol: true, hasHandles: h,
						opaqueOol: opOol, rawHandles: rawH, encodable: enc, inlineSize: 16,
					}
				}
				return mkRaw(true, t.TypeShapeV2.MaxHandles > 0)
			}
			if tb := c.tablesByFQ[fq]; tb != nil {
				if !el.Nullable && c.isEmittableTable(c.cyclic, tb) {
					b, h := false, tb.IsResourceType() || tb.TypeShapeV2.MaxHandles > 0
					for _, m := range tb.Members {
						if c.irTypeBorrows(c.cyclic, c.wrappers, fuel-1, m.Type) {
							b = true
						}
						if c.irTypeHasHandles(fuel-1, m.Type) {
							h = true
						}
					}
					return serverType{
						kind: srvCompoundVec, irType: t, rsName: typeIdent(fq), declFQ: fq,
						elemIRType: el, elemNullable: false, elemBorrows: b, elemHasHandles: h,
						nullable: t.Nullable, borrowed: true, hasOol: true, hasHandles: h,
						inlineSize: 16, encodable: true,
					}
				}
				return mkRaw(true, t.TypeShapeV2.MaxHandles > 0)
			}
			if u := c.unionsByFQ[fq]; u != nil {
				if c.isEmittableUnion(c.cyclic, u) {
					b, h := false, u.IsResourceType() || u.TypeShapeV2.MaxHandles > 0
					for _, m := range u.Members {
						if c.irTypeBorrows(c.cyclic, c.wrappers, fuel-1, m.Type) {
							b = true
						}
						if c.irTypeHasHandles(fuel-1, m.Type) {
							h = true
						}
					}
					return serverType{
						kind: srvCompoundVec, irType: t, rsName: typeIdent(fq), declFQ: fq,
						elemIRType: el, elemNullable: el.Nullable, elemBorrows: b, elemHasHandles: h,
						nullable: t.Nullable, borrowed: true, hasOol: true, hasHandles: h,
						inlineSize: 16, encodable: true,
					}
				}
				return mkRaw(true, t.TypeShapeV2.MaxHandles > 0)
			}
			return mkRaw(true, t.TypeShapeV2.MaxHandles > 0 || c.irTypeHasHandles(fuel-1, el))
		default:
			return mkRaw(true, t.TypeShapeV2.MaxHandles > 0 || c.irTypeHasHandles(fuel-1, el))
		}
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if e := c.enumsByFQ[fq]; e != nil {
			if t.Nullable || len(e.Members) == 0 {
				return mkRaw(false, false)
			}
			_, sz, _ := primRustName(e.Type)
			return serverType{kind: srvEnum, irType: t, rsName: typeIdent(fq), declFQ: fq, primSub: e.Type, strict: e.IsStrict(), inlineSize: sz, encodable: true}
		}
		if b := c.bitsByFQ[fq]; b != nil {
			if t.Nullable {
				return mkRaw(false, false)
			}
			_, sz, _ := primRustName(b.Type.PrimitiveSubtype)
			return serverType{kind: srvBits, irType: t, rsName: typeIdent(fq), declFQ: fq, primSub: b.Type.PrimitiveSubtype, strict: b.IsStrict(), inlineSize: sz, encodable: true}
		}
		if c.protocolsByFQ[fq] != nil {
			return serverType{
				kind: srvHandle, irType: t, hk: c.classifyEndpoint(fidlgen.ClientRole, fq),
				nullable: t.Nullable, objType: zxEndpointObjType, rights: zxEndpointRights,
				hasHandles: true, inlineSize: 4, encodable: true,
			}
		}
		if s := c.structsByFQ[fq]; s != nil {
			if c.isEmittableStruct(c.cyclic, c.wrappers, s) {
				b, ool, h := false, s.TypeShapeV2.MaxOutOfLine > 0, s.IsResourceType() || s.TypeShapeV2.MaxHandles > 0
				opOol, rawH, enc := false, false, true
				for _, m := range s.Members {
					if c.irTypeBorrows(c.cyclic, c.wrappers, fuel-1, m.Type) {
						b = true
					}
					if c.irTypeHasOol(fuel-1, m.Type) {
						ool = true
					}
					if c.irTypeHasHandles(fuel-1, m.Type) {
						h = true
					}
					mc := c.classifyServerFuel(fuel-1, m.Type)
					opOol = opOol || mc.opaqueOol
					rawH = rawH || mc.rawHandles
					enc = enc && mc.encodable
				}
				if t.Nullable {
					return serverType{
						kind: srvBox, irType: t, rsName: typeIdent(fq), declFQ: fq, nullable: true,
						borrowed: b, hasOol: true, hasHandles: h, opaqueOol: opOol, rawHandles: rawH,
						encodable: enc, inlineSize: 8,
					}
				}
				return serverType{
					kind: srvStruct, irType: t, rsName: typeIdent(fq), declFQ: fq,
					borrowed: b, hasOol: ool, hasHandles: h, opaqueOol: opOol, rawHandles: rawH,
					encodable: enc, inlineSize: s.TypeShapeV2.InlineSize,
				}
			}
			return mkRaw(t.Nullable || t.TypeShapeV2.MaxOutOfLine > 0, t.TypeShapeV2.MaxHandles > 0)
		}
		if tb := c.tablesByFQ[fq]; tb != nil {
			if !t.Nullable && c.isEmittableTable(c.cyclic, tb) {
				b, h := false, tb.IsResourceType() || tb.TypeShapeV2.MaxHandles > 0
				for _, m := range tb.Members {
					if c.irTypeBorrows(c.cyclic, c.wrappers, fuel-1, m.Type) {
						b = true
					}
					if c.irTypeHasHandles(fuel-1, m.Type) {
						h = true
					}
				}
				return serverType{
					kind: srvTable, irType: t, rsName: typeIdent(fq), declFQ: fq,
					borrowed: b, hasOol: true, hasHandles: h, inlineSize: 16, encodable: true,
				}
			}
			return mkRaw(true, t.TypeShapeV2.MaxHandles > 0)
		}
		if u := c.unionsByFQ[fq]; u != nil {
			if c.isEmittableUnion(c.cyclic, u) {
				b, h := false, u.IsResourceType() || u.TypeShapeV2.MaxHandles > 0
				for _, m := range u.Members {
					if c.irTypeBorrows(c.cyclic, c.wrappers, fuel-1, m.Type) {
						b = true
					}
					if c.irTypeHasHandles(fuel-1, m.Type) {
						h = true
					}
				}
				return serverType{
					kind: srvUnion, irType: t, rsName: typeIdent(fq), declFQ: fq,
					strict: u.IsStrict(), nullable: t.Nullable, borrowed: b, hasOol: true,
					hasHandles: h, inlineSize: 16, encodable: true,
				}
			}
			return mkRaw(true, t.TypeShapeV2.MaxHandles > 0)
		}
		return mkRaw(t.Nullable || t.TypeShapeV2.MaxOutOfLine > 0, t.TypeShapeV2.MaxHandles > 0)
	default:
		return mkRaw(t.TypeShapeV2.MaxOutOfLine > 0, t.TypeShapeV2.MaxHandles > 0)
	}
}

// isWireViewFieldOpaque returns true iff `Types` (`wireView` mode) emits
// `EncodedView<'a>` for `t` inside a struct/table/union.
func (c *schemaCtx) isWireViewFieldOpaque(t fidlgen.Type) bool {
	return c.classifyServer(t).kind == srvRaw
}

type reqFieldPlan struct {
	fidlName  string
	fieldName string // ConformanceRequest variant field name
	offset    int    // 16 + member.FieldShapeV2.Offset
	rawTy     serverType
	ty        serverType // after sanitizeOpaqueOol
	irType    fidlgen.Type
}

type structServerPlan struct {
	short        string
	wrapShort    string
	isEmpty      bool
	inlineSize   int
	maxHandles   int
	reqFields    []reqFieldPlan
	canSendTyped bool
	sendFields   []reqFieldPlan
	hasOpaqueReq bool
}

func (c *schemaCtx) planStructServer(short string) structServerPlan {
	ws := c.wrapShort(short)
	ps := c.payloadStruct(short)
	isEmpty := c.isEmptyStructShort(short)
	maxH := ps.TypeShapeV2.MaxHandles
	if maxH > 64 {
		maxH = 64
	}
	rawFields := make([]reqFieldPlan, len(ps.Members))
	for i, m := range ps.Members {
		fname := string(m.Name)
		if isEmpty {
			fname = "inner"
		}
		ct := c.classifyServer(m.Type)
		rawFields[i] = reqFieldPlan{
			fidlName:  fname,
			fieldName: serverFieldIdent(fname),
			offset:    16 + m.FieldShapeV2.Offset,
			rawTy:     ct,
			ty:        ct,
			irType:    m.Type,
		}
	}
	// sanitizeOpaqueOol
	sanitized := make([]reqFieldPlan, len(rawFields))
	copy(sanitized, rawFields)
	demote := false
	for i := range sanitized {
		restConsumes := false
		for j := i + 1; j < len(sanitized); j++ {
			if sanitized[j].ty.consumesOol() {
				restConsumes = true
				break
			}
		}
		if demote {
			if sanitized[i].ty.consumesOol() {
				sanitized[i].ty.kind = srvRaw
				sanitized[i].ty.opaqueOol = true
				sanitized[i].ty.rawHandles = sanitized[i].ty.hasHandles
			}
		} else if sanitized[i].ty.opaqueOol && (sanitized[i].ty.consumesOol() || restConsumes) {
			if sanitized[i].ty.consumesOol() {
				sanitized[i].ty.kind = srvRaw
				sanitized[i].ty.opaqueOol = true
				sanitized[i].ty.rawHandles = sanitized[i].ty.hasHandles
			}
			demote = true
		}
	}
	hasOpaque := false
	for _, f := range sanitized {
		if f.ty.kind == srvRaw || f.ty.opaqueOol || f.ty.rawHandles || !f.ty.encodable {
			hasOpaque = true
		}
	}
	canSend := true
	for _, f := range rawFields {
		if !f.rawTy.encodable {
			canSend = false
			break
		}
	}
	return structServerPlan{
		short:        short,
		wrapShort:    ws,
		isEmpty:      isEmpty,
		inlineSize:   ps.TypeShapeV2.InlineSize,
		maxHandles:   maxH,
		reqFields:    sanitized,
		canSendTyped: canSend,
		sendFields:   rawFields,
		hasOpaqueReq: hasOpaque,
	}
}

// ---- AsyncClient facet classification (mirrors AsyncClient/Plan.lean) ----

type asyncKind int

const (
	asyncPrim asyncKind = iota
	asyncEnum
	asyncBits
	asyncHandle
	asyncString
	asyncBytes
	asyncBoolVec
	asyncScalarVec
	asyncStringVec
	asyncStructVec
	asyncTable
	asyncUnion
	asyncRaw
)

type asyncType struct {
	kind         asyncKind
	irType       fidlgen.Type
	primSub      fidlgen.PrimitiveSubtype
	declFQ       string
	rsName       string
	strict       bool
	nullable     bool
	elemNullable bool
	hk           handleKind
	hasHandles   bool
	hasOol       bool
}

func (c *schemaCtx) isSimpleAsyncStructElem(t fidlgen.Type) bool {
	switch t.Kind {
	case fidlgen.PrimitiveType, fidlgen.StringType:
		return true
	case fidlgen.VectorType:
		return t.ElementType.Kind == fidlgen.PrimitiveType && t.ElementType.PrimitiveSubtype == fidlgen.Uint8
	case fidlgen.IdentifierType:
		if t.Nullable {
			return false
		}
		fq := string(t.Identifier)
		if e := c.enumsByFQ[fq]; e != nil {
			return len(e.Members) > 0
		}
		return c.bitsByFQ[fq] != nil
	default:
		return false
	}
}

func (c *schemaCtx) isSimpleAsyncStruct(s *fidlgen.Struct) bool {
	fq := string(s.Name)
	if s.IsAnonymous() || s.IsEmptySuccessStruct || c.wrappers[fq] || s.IsResourceType() || s.TypeShapeV2.MaxHandles != 0 || len(s.Members) == 0 {
		return false
	}
	for _, m := range s.Members {
		if !c.isSimpleAsyncStructElem(m.Type) {
			return false
		}
	}
	return true
}

func (c *schemaCtx) classifyAsync(t fidlgen.Type) asyncType {
	switch t.Kind {
	case fidlgen.PrimitiveType:
		if _, _, ok := primRustName(t.PrimitiveSubtype); ok {
			return asyncType{kind: asyncPrim, irType: t, primSub: t.PrimitiveSubtype}
		}
		return asyncType{kind: asyncRaw, irType: t, hasOol: true}
	case fidlgen.StringType:
		return asyncType{kind: asyncString, irType: t, nullable: t.Nullable, hasOol: true}
	case fidlgen.HandleType:
		return asyncType{kind: asyncHandle, irType: t, hk: classifyHandleSubtype(t.HandleSubtype, t.ObjType), nullable: t.Nullable, hasHandles: true}
	case fidlgen.EndpointType:
		return asyncType{kind: asyncHandle, irType: t, hk: c.classifyEndpoint(t.Role, string(t.Protocol)), nullable: t.Nullable, hasHandles: true}
	case fidlgen.InternalType:
		if t.InternalSubtype == fidlgen.FrameworkErr {
			return asyncType{kind: asyncPrim, irType: t, primSub: fidlgen.Int32}
		}
		return asyncType{kind: asyncRaw, irType: t, hasOol: true}
	case fidlgen.VectorType:
		el := *t.ElementType
		switch el.Kind {
		case fidlgen.PrimitiveType:
			if el.PrimitiveSubtype == fidlgen.Uint8 {
				return asyncType{kind: asyncBytes, irType: t, nullable: t.Nullable, hasOol: true}
			}
			if el.PrimitiveSubtype == fidlgen.Bool {
				return asyncType{kind: asyncBoolVec, irType: t, nullable: t.Nullable, hasOol: true}
			}
			if el.PrimitiveSubtype == fidlgen.Float32 || el.PrimitiveSubtype == fidlgen.Float64 {
				return asyncType{kind: asyncRaw, irType: t, hasOol: true}
			}
			if _, _, ok := primRustName(el.PrimitiveSubtype); ok {
				return asyncType{kind: asyncScalarVec, irType: t, primSub: el.PrimitiveSubtype, nullable: t.Nullable, hasOol: true}
			}
			return asyncType{kind: asyncRaw, irType: t, hasOol: true}
		case fidlgen.StringType:
			return asyncType{kind: asyncStringVec, irType: t, elemNullable: el.Nullable, nullable: t.Nullable, hasOol: true}
		case fidlgen.IdentifierType:
			if !el.Nullable {
				fq := string(el.Identifier)
				if s := c.structsByFQ[fq]; s != nil && c.isSimpleAsyncStruct(s) {
					return asyncType{kind: asyncStructVec, irType: t, declFQ: fq, rsName: typeIdent(fq), nullable: t.Nullable, hasOol: true}
				}
			}
			return asyncType{kind: asyncRaw, irType: t, hasOol: true}
		default:
			return asyncType{kind: asyncRaw, irType: t, hasOol: true}
		}
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if e := c.enumsByFQ[fq]; e != nil {
			if t.Nullable || len(e.Members) == 0 {
				return asyncType{kind: asyncRaw, irType: t, hasOol: true}
			}
			return asyncType{kind: asyncEnum, irType: t, declFQ: fq, rsName: typeIdent(fq), primSub: e.Type, strict: e.IsStrict()}
		}
		if b := c.bitsByFQ[fq]; b != nil {
			if t.Nullable {
				return asyncType{kind: asyncRaw, irType: t, hasOol: true}
			}
			return asyncType{kind: asyncBits, irType: t, declFQ: fq, rsName: typeIdent(fq), primSub: b.Type.PrimitiveSubtype}
		}
		if c.protocolsByFQ[fq] != nil {
			return asyncType{kind: asyncHandle, irType: t, hk: c.classifyEndpoint(fidlgen.ClientRole, fq), nullable: t.Nullable, hasHandles: true}
		}
		if tb := c.tablesByFQ[fq]; tb != nil {
			if !t.Nullable && len(tb.Members) > 0 && c.isEmittableTable(c.cyclic, tb) {
				hasH := tb.IsResourceType() || tb.TypeShapeV2.MaxHandles > 0
				for _, m := range tb.Members {
					if c.irTypeHasHandles(irAnalysisFuel, m.Type) {
						hasH = true
					}
				}
				return asyncType{kind: asyncTable, irType: t, declFQ: fq, rsName: typeIdent(fq), hasHandles: hasH, hasOol: true}
			}
			return asyncType{kind: asyncRaw, irType: t, hasOol: true}
		}
		if u := c.unionsByFQ[fq]; u != nil {
			if !t.Nullable && c.isEmittableUnion(c.cyclic, u) {
				hasH := u.IsResourceType() || u.TypeShapeV2.MaxHandles > 0
				for _, m := range u.Members {
					if c.irTypeHasHandles(irAnalysisFuel, m.Type) {
						hasH = true
					}
				}
				return asyncType{kind: asyncUnion, irType: t, declFQ: fq, rsName: typeIdent(fq), hasHandles: hasH, hasOol: true}
			}
			return asyncType{kind: asyncRaw, irType: t, hasOol: true}
		}
		return asyncType{kind: asyncRaw, irType: t, hasOol: true}
	default:
		return asyncType{kind: asyncRaw, irType: t, hasOol: true}
	}
}

func (at asyncType) decodable() bool {
	switch at.kind {
	case asyncRaw, asyncScalarVec, asyncStructVec, asyncTable, asyncUnion:
		return false
	default:
		return true
	}
}

type asyncFieldPlan struct {
	fidlName string
	ty       asyncType
	irType   fidlgen.Type
}

type structAsyncPlan struct {
	wrapShort       string
	canEncodeReq    bool
	reqMaxHandles   int
	reqFields       []asyncFieldPlan
	eventTyped      bool
	eventMaxHandles int
	eventFields     []asyncFieldPlan
}

func (c *schemaCtx) planStructAsync(short string) structAsyncPlan {
	ws := c.wrapShort(short)
	ps := c.payloadStruct(short)
	isEmpty := c.isEmptyStructShort(short)
	maxH := ps.TypeShapeV2.MaxHandles
	if maxH > 64 {
		maxH = 64
	}
	fields := make([]asyncFieldPlan, len(ps.Members))
	canEnc := len(ps.Members) > 0
	allDec := len(ps.Members) > 0
	for i, m := range ps.Members {
		fname := string(m.Name)
		if isEmpty {
			fname = "inner"
		}
		at := c.classifyAsync(m.Type)
		fields[i] = asyncFieldPlan{fidlName: fname, ty: at, irType: m.Type}
		if at.kind == asyncRaw {
			canEnc = false
		}
		if !at.decodable() {
			allDec = false
		}
	}
	// noOolAfterStringVec
	if allDec {
		for i, f := range fields {
			if f.ty.kind == asyncStringVec {
				for j := i + 1; j < len(fields); j++ {
					if fields[j].ty.hasOol {
						allDec = false
						break
					}
				}
			}
		}
	}
	return structAsyncPlan{
		wrapShort:       ws,
		canEncodeReq:    canEnc,
		reqMaxHandles:   maxH,
		reqFields:       fields,
		eventTyped:      allDec,
		eventMaxHandles: maxH,
		eventFields:     fields,
	}
}

// ---- SyncClient facet classification (mirrors SyncClient.lean) ----

type syncKind int

const (
	syncPrim syncKind = iota
	syncEnum
	syncBits
	syncHandle
	syncString
	syncBytes
	syncBoolVec
	syncStringVec
	syncStructVec
	syncStruct
	syncTable
	syncUnion
	syncRaw
)

type syncType struct {
	kind         syncKind
	irType       fidlgen.Type
	primSub      fidlgen.PrimitiveSubtype
	declFQ       string
	rsName       string
	nullable     bool
	elemNullable bool
	hk           handleKind
	hasHandles   bool
	hasOol       bool
}

func (c *schemaCtx) isSimpleClientType(t fidlgen.Type) bool {
	switch t.Kind {
	case fidlgen.PrimitiveType, fidlgen.StringType, fidlgen.HandleType, fidlgen.EndpointType:
		return true
	case fidlgen.InternalType:
		return t.InternalSubtype == fidlgen.FrameworkErr
	case fidlgen.VectorType:
		return t.ElementType.Kind == fidlgen.PrimitiveType && t.ElementType.PrimitiveSubtype == fidlgen.Uint8
	case fidlgen.IdentifierType:
		if t.Nullable {
			return false
		}
		fq := string(t.Identifier)
		if e := c.enumsByFQ[fq]; e != nil {
			return len(e.Members) > 0
		}
		return c.bitsByFQ[fq] != nil || c.protocolsByFQ[fq] != nil
	default:
		return false
	}
}

func (c *schemaCtx) isSyncTableFieldType(fuel int, t fidlgen.Type) bool {
	if fuel <= 0 {
		return false
	}
	if c.isSimpleClientType(t) {
		return t.Kind != fidlgen.HandleType && t.Kind != fidlgen.EndpointType
	}
	if t.Kind == fidlgen.IdentifierType && !t.Nullable {
		if sub := c.tablesByFQ[string(t.Identifier)]; sub != nil {
			if sub.IsResourceType() || len(sub.Members) == 0 || sub.TypeShapeV2.MaxHandles != 0 {
				return false
			}
			for _, m := range sub.Members {
				if !c.isSyncTableFieldType(fuel-1, m.Type) {
					return false
				}
			}
			return true
		}
	}
	return false
}

func (c *schemaCtx) isSimpleSyncStruct(s *fidlgen.Struct) bool {
	fq := string(s.Name)
	if s.IsAnonymous() || s.IsEmptySuccessStruct || c.wrappers[fq] || len(s.Members) == 0 {
		return false
	}
	for _, m := range s.Members {
		if !c.isSimpleClientType(m.Type) {
			return false
		}
	}
	return true
}

func simpleStructBorrows(s *fidlgen.Struct) bool {
	for _, m := range s.Members {
		if m.Type.Kind == fidlgen.StringType || (m.Type.Kind == fidlgen.VectorType && m.Type.ElementType.Kind == fidlgen.PrimitiveType && m.Type.ElementType.PrimitiveSubtype == fidlgen.Uint8) {
			return true
		}
	}
	return false
}

func (c *schemaCtx) classifySync(t fidlgen.Type) syncType {
	switch t.Kind {
	case fidlgen.PrimitiveType:
		if _, _, ok := primRustName(t.PrimitiveSubtype); ok {
			return syncType{kind: syncPrim, irType: t, primSub: t.PrimitiveSubtype}
		}
		return syncType{kind: syncRaw, irType: t, hasOol: true}
	case fidlgen.StringType:
		return syncType{kind: syncString, irType: t, nullable: t.Nullable, hasOol: true}
	case fidlgen.HandleType:
		return syncType{kind: syncHandle, irType: t, hk: classifyHandleSubtype(t.HandleSubtype, t.ObjType), nullable: t.Nullable, hasHandles: true}
	case fidlgen.EndpointType:
		return syncType{kind: syncHandle, irType: t, hk: c.classifyEndpoint(t.Role, string(t.Protocol)), nullable: t.Nullable, hasHandles: true}
	case fidlgen.InternalType:
		if t.InternalSubtype == fidlgen.FrameworkErr {
			return syncType{kind: syncPrim, irType: t, primSub: fidlgen.Int32}
		}
		return syncType{kind: syncRaw, irType: t, hasOol: true}
	case fidlgen.VectorType:
		el := *t.ElementType
		switch el.Kind {
		case fidlgen.PrimitiveType:
			if el.PrimitiveSubtype == fidlgen.Uint8 {
				return syncType{kind: syncBytes, irType: t, nullable: t.Nullable, hasOol: true}
			}
			if el.PrimitiveSubtype == fidlgen.Bool {
				return syncType{kind: syncBoolVec, irType: t, nullable: t.Nullable, hasOol: true}
			}
			return syncType{kind: syncRaw, irType: t, hasOol: true}
		case fidlgen.StringType:
			return syncType{kind: syncStringVec, irType: t, elemNullable: el.Nullable, nullable: t.Nullable, hasOol: true}
		case fidlgen.IdentifierType:
			if !el.Nullable {
				fq := string(el.Identifier)
				if s := c.structsByFQ[fq]; s != nil && s.TypeShapeV2.MaxHandles == 0 && c.isSimpleSyncStruct(s) {
					return syncType{kind: syncStructVec, irType: t, declFQ: fq, rsName: typeIdent(fq), nullable: t.Nullable, hasOol: true}
				}
			}
			return syncType{kind: syncRaw, irType: t, hasOol: true}
		default:
			return syncType{kind: syncRaw, irType: t, hasOol: true}
		}
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if e := c.enumsByFQ[fq]; e != nil {
			if t.Nullable || len(e.Members) == 0 {
				return syncType{kind: syncRaw, irType: t, hasOol: true}
			}
			return syncType{kind: syncEnum, irType: t, declFQ: fq, rsName: typeIdent(fq)}
		}
		if c.bitsByFQ[fq] != nil {
			if t.Nullable {
				return syncType{kind: syncRaw, irType: t, hasOol: true}
			}
			return syncType{kind: syncBits, irType: t, declFQ: fq, rsName: typeIdent(fq)}
		}
		if c.protocolsByFQ[fq] != nil {
			return syncType{kind: syncHandle, irType: t, hk: c.classifyEndpoint(fidlgen.ClientRole, fq), nullable: t.Nullable, hasHandles: true}
		}
		if s := c.structsByFQ[fq]; s != nil {
			if !t.Nullable && c.isSimpleSyncStruct(s) {
				return syncType{kind: syncStruct, irType: t, declFQ: fq, rsName: typeIdent(fq), hasOol: simpleStructBorrows(s)}
			}
			return syncType{kind: syncRaw, irType: t, hasOol: true}
		}
		if tb := c.tablesByFQ[fq]; tb != nil {
			if !t.Nullable && !tb.IsResourceType() && len(tb.Members) > 0 && tb.TypeShapeV2.MaxHandles == 0 {
				ok := true
				for _, m := range tb.Members {
					if !c.isSyncTableFieldType(irAnalysisFuel, m.Type) {
						ok = false
						break
					}
				}
				if ok {
					return syncType{kind: syncTable, irType: t, declFQ: fq, rsName: typeIdent(fq), hasHandles: false, hasOol: true}
				}
			}
			return syncType{kind: syncRaw, irType: t, hasOol: true}
		}
		if u := c.unionsByFQ[fq]; u != nil {
			if !t.Nullable && !u.IsResult && len(u.Members) > 0 {
				ok := true
				for _, m := range u.Members {
					if !c.isSimpleClientType(m.Type) {
						ok = false
						break
					}
				}
				if ok {
					hasH := u.IsResourceType() || u.TypeShapeV2.MaxHandles > 0
					for _, m := range u.Members {
						if c.irTypeHasHandles(irAnalysisFuel, m.Type) {
							hasH = true
						}
					}
					return syncType{kind: syncUnion, irType: t, declFQ: fq, rsName: typeIdent(fq), hasHandles: hasH, hasOol: true}
				}
			}
			return syncType{kind: syncRaw, irType: t, hasOol: true}
		}
		return syncType{kind: syncRaw, irType: t, hasOol: true}
	default:
		return syncType{kind: syncRaw, irType: t, hasOol: true}
	}
}

type structSyncPlan struct {
	wrapShort   string
	canEncode   bool
	fnName      string
	takesReqBuf bool
	fields      []syncFieldPlan
}

type syncFieldPlan struct {
	fidlName string
	ty       syncType
	irType   fidlgen.Type
}

func (c *schemaCtx) planStructSync(short string) structSyncPlan {
	ws := c.wrapShort(short)
	ps := c.payloadStruct(short)
	isEmpty := c.isEmptyStructShort(short)
	fields := make([]syncFieldPlan, len(ps.Members))
	canEnc := true
	hasOol := ps.TypeShapeV2.MaxOutOfLine > 0
	for i, m := range ps.Members {
		fname := string(m.Name)
		if isEmpty {
			fname = "inner"
		}
		st := c.classifySync(m.Type)
		fields[i] = syncFieldPlan{fidlName: fname, ty: st, irType: m.Type}
		if st.kind == syncRaw {
			canEnc = false
		}
		if st.hasOol {
			hasOol = true
		}
	}
	baseFn := syncMethodIdent("Check" + ws)
	maxW := maxMsgBytesOfShape(ps.TypeShapeV2)
	fnName := baseFn
	takesBuf := false
	if !hasOol && maxW <= maxStackReqBytes {
		fnName = baseFn
		takesBuf = false
	} else if maxW <= maxStackReqBytes {
		fnName = baseFn + "_into"
		takesBuf = true
	} else {
		fnName = baseFn
		takesBuf = true
	}
	return structSyncPlan{
		wrapShort:   ws,
		canEncode:   canEnc,
		fnName:      fnName,
		takesReqBuf: takesBuf,
		fields:      fields,
	}
}

// ---- Persist facet classification (mirrors Persist.lean sliceOwned) ----

func (c *schemaCtx) isPersistableType(fuel int, t fidlgen.Type) bool {
	if fuel <= 0 {
		return false
	}
	switch t.Kind {
	case fidlgen.PrimitiveType:
		_, _, ok := primRustName(t.PrimitiveSubtype)
		return ok
	case fidlgen.StringType:
		return true
	case fidlgen.VectorType:
		el := *t.ElementType
		if el.Kind == fidlgen.PrimitiveType {
			_, _, ok := primRustName(el.PrimitiveSubtype)
			return ok
		}
		return el.Kind == fidlgen.StringType
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if e := c.enumsByFQ[fq]; e != nil {
			_, _, ok := primRustName(e.Type)
			return !t.Nullable && len(e.Members) > 0 && ok
		}
		if b := c.bitsByFQ[fq]; b != nil {
			_, _, ok := primRustName(b.Type.PrimitiveSubtype)
			return !t.Nullable && ok
		}
		emptyCyclic := map[string]bool{}
		if s := c.structsByFQ[fq]; s != nil {
			if s.IsResourceType() || !c.isEmittableStruct(emptyCyclic, c.persistWrappers, s) || c.cyclic[fq] || s.TypeShapeV2.MaxHandles != 0 {
				return false
			}
			for _, m := range s.Members {
				if !c.isPersistableType(fuel-1, m.Type) {
					return false
				}
			}
			return true
		}
		if tb := c.tablesByFQ[fq]; tb != nil {
			if t.Nullable || tb.IsResourceType() || c.cyclic[fq] || tb.TypeShapeV2.MaxHandles != 0 {
				return false
			}
			for _, m := range tb.Members {
				if !c.isPersistableType(fuel-1, m.Type) {
					return false
				}
			}
			return true
		}
		if u := c.unionsByFQ[fq]; u != nil {
			if u.IsResourceType() || !c.isEmittableUnion(emptyCyclic, u) || c.cyclic[fq] || u.TypeShapeV2.MaxHandles != 0 {
				return false
			}
			for _, m := range u.Members {
				if !c.isPersistableType(fuel-1, m.Type) {
					return false
				}
			}
			return true
		}
		return false
	default:
		return false
	}
}

func (c *schemaCtx) isPersistableDecl(fq string) bool {
	return c.isPersistableType(irAnalysisFuel, fidlgen.Type{
		Kind:       fidlgen.IdentifierType,
		Identifier: fidlgen.EncodedCompoundIdentifier(fq),
	})
}

func (c *schemaCtx) persistNeedsDistinctView(fuel int, t fidlgen.Type) bool {
	if fuel <= 0 {
		return false
	}
	if t.Kind == fidlgen.VectorType {
		return !(t.ElementType.Kind == fidlgen.PrimitiveType && t.ElementType.PrimitiveSubtype == fidlgen.Uint8)
	}
	if t.Kind == fidlgen.IdentifierType {
		fq := string(t.Identifier)
		if s := c.structsByFQ[fq]; s != nil {
			for _, m := range s.Members {
				if c.persistNeedsDistinctView(fuel-1, m.Type) {
					return true
				}
			}
		} else if tb := c.tablesByFQ[fq]; tb != nil {
			for _, m := range tb.Members {
				if c.persistNeedsDistinctView(fuel-1, m.Type) {
					return true
				}
			}
		} else if u := c.unionsByFQ[fq]; u != nil {
			for _, m := range u.Members {
				if c.persistNeedsDistinctView(fuel-1, m.Type) {
					return true
				}
			}
		}
	}
	return false
}

func (c *schemaCtx) persistStructNeedsDistinctView(short string) bool {
	s := c.structsByShort[short]
	if s == nil {
		return false
	}
	return c.persistNeedsDistinctView(irAnalysisFuel, fidlgen.Type{
		Kind:       fidlgen.IdentifierType,
		Identifier: s.Name,
	})
}

func (c *schemaCtx) persistDeclNeedsDistinctView(fq string) bool {
	return c.persistNeedsDistinctView(irAnalysisFuel, fidlgen.Type{
		Kind:       fidlgen.IdentifierType,
		Identifier: fidlgen.EncodedCompoundIdentifier(fq),
	})
}

func sortedTableMembers(t *fidlgen.Table) []fidlgen.TableMember {
	out := make([]fidlgen.TableMember, len(t.Members))
	copy(out, t.Members)
	sort.Slice(out, func(i, j int) bool { return out[i].Ordinal < out[j].Ordinal })
	return out
}

func sortedUnionMembers(u *fidlgen.Union) []fidlgen.UnionMember {
	out := make([]fidlgen.UnionMember, len(u.Members))
	copy(out, u.Members)
	sort.Slice(out, func(i, j int) bool { return out[i].Ordinal < out[j].Ordinal })
	return out
}

// checkStructDecl returns the FQ name for a short name if it is a struct.
func (c *schemaCtx) mustStruct(short string) (*fidlgen.Struct, error) {
	s := c.structsByShort[short]
	if s == nil {
		return nil, fmt.Errorf("unknown struct %q", short)
	}
	return s, nil
}
