// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package rust_curry

import (
	"encoding/hex"
	"fmt"
	"math"
	"strconv"
	"strings"
	"unicode/utf8"

	"go.fuchsia.dev/fuchsia/tools/fidl/gidl/lib/ir"
	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgen"
)

type codeBuilder struct {
	nextID int
	stmts  []string
	defers []string
}

func (b *codeBuilder) fresh(prefix string) string {
	id := b.nextID
	b.nextID++
	return fmt.Sprintf("%s_%d", prefix, id)
}

func (b *codeBuilder) stmt(format string, args ...any) {
	b.stmts = append(b.stmts, fmt.Sprintf(format, args...))
}

func (b *codeBuilder) deferStmt(format string, args ...any) {
	b.defers = append(b.defers, fmt.Sprintf(format, args...))
}

func (b *codeBuilder) renderStmts(indent string) string {
	var sb strings.Builder
	for _, s := range b.stmts {
		sb.WriteString(indent)
		sb.WriteString(s)
		sb.WriteByte('\n')
	}
	return sb.String()
}

func (b *codeBuilder) renderDefers(indent string) string {
	var sb strings.Builder
	for i := len(b.defers) - 1; i >= 0; i-- {
		sb.WriteString(indent)
		sb.WriteString(b.defers[i])
		sb.WriteByte('\n')
	}
	return sb.String()
}

func (b *codeBuilder) emitStrExpr(s string) string {
	if isSimpleASCII(s) && len(s) <= 128 {
		return strconv.Quote(s)
	}
	v := b.fresh("s")
	b.stmt("let %s = %s::decode_hex_str(%q);", v, utilCrate, hex.EncodeToString([]byte(s)))
	return v + ".as_str()"
}

func isSimpleASCII(s string) bool {
	for i := 0; i < len(s); i++ {
		c := s[i]
		if c < 0x20 || c > 0x7e || c == '"' || c == '\\' {
			return false
		}
	}
	return true
}

func (b *codeBuilder) emitBytesExpr(data []byte) string {
	if len(data) == 0 {
		return "&[]"
	}
	v := b.fresh("bytes")
	b.stmt("let %s = %s::decode_hex(%q);", v, utilCrate, hex.EncodeToString(data))
	return v + ".as_slice()"
}

func (b *codeBuilder) emitPrimExpr(sub fidlgen.PrimitiveSubtype, val ir.Value) (string, bool) {
	switch sub {
	case fidlgen.Bool:
		bv, ok := val.(bool)
		if !ok {
			return "", false
		}
		if bv {
			return "true", true
		}
		return "false", true
	case fidlgen.Int8, fidlgen.Int16, fidlgen.Int32, fidlgen.Int64:
		rs, _, _ := primRustName(sub)
		switch v := val.(type) {
		case int64:
			return fmt.Sprintf("%d%s", v, rs), true
		case uint64:
			return fmt.Sprintf("%d%s", v, rs), true
		default:
			return "", false
		}
	case fidlgen.Uint8, fidlgen.Uint16, fidlgen.Uint32, fidlgen.Uint64:
		rs, _, _ := primRustName(sub)
		switch v := val.(type) {
		case uint64:
			return fmt.Sprintf("%d%s", v, rs), true
		case int64:
			if v < 0 {
				return "", false
			}
			return fmt.Sprintf("%d%s", v, rs), true
		default:
			return "", false
		}
	case fidlgen.Float32:
		switch v := val.(type) {
		case float64:
			return fmt.Sprintf("f32::from_bits(0x%08xu32)", math.Float32bits(float32(v))), true
		case ir.RawFloat:
			return fmt.Sprintf("f32::from_bits(0x%08xu32)", uint32(v)), true
		default:
			return "", false
		}
	case fidlgen.Float64:
		switch v := val.(type) {
		case float64:
			return fmt.Sprintf("f64::from_bits(0x%016xu64)", math.Float64bits(v)), true
		case ir.RawFloat:
			return fmt.Sprintf("f64::from_bits(0x%016xu64)", uint64(v)), true
		default:
			return "", false
		}
	default:
		return "", false
	}
}

func intValAsString(val ir.Value) (string, bool) {
	switch v := val.(type) {
	case int64:
		return strconv.FormatInt(v, 10), true
	case uint64:
		return strconv.FormatUint(v, 10), true
	default:
		return "", false
	}
}

func (b *codeBuilder) emitEnumExpr(crate string, e *fidlgen.Enum, val ir.Value) (string, bool) {
	rs := typeIdent(string(e.Name))
	if e.IsStrict() {
		want, ok := intValAsString(val)
		if !ok {
			return "", false
		}
		for _, m := range e.Members {
			if m.Value.Value == want {
				return fmt.Sprintf("%s::%s::%s", crate, rs, variantIdent(string(m.Name))), true
			}
		}
		// Unknown strict enum value is unrepresentable in safe Rust.
		return "", false
	}
	raw, ok := b.emitPrimExpr(e.Type, val)
	if !ok {
		return "", false
	}
	return fmt.Sprintf("%s::%s::from_raw_allow_unknown(%s)", crate, rs, raw), true
}

func (b *codeBuilder) emitBitsExpr(crate string, bi *fidlgen.Bits, val ir.Value) (string, bool) {
	rs := typeIdent(string(bi.Name))
	raw, ok := b.emitPrimExpr(bi.Type.PrimitiveSubtype, val)
	if !ok {
		return "", false
	}
	return fmt.Sprintf("%s::%s::from_bits_retain(%s)", crate, rs, raw), true
}

func (b *codeBuilder) emitHandleExpr(hk handleKind, nullable bool, val ir.Value, usedHandles *[]int) (string, bool) {
	if val == nil {
		if !nullable {
			return "", false
		}
		if hk.tag == "generic" {
			return "vx_zx::NullableHandle::invalid()", true
		}
		return "None", true
	}
	var idx int
	switch v := val.(type) {
	case ir.Handle:
		idx = int(v)
	case ir.RestrictedHandle:
		idx = int(v.Handle)
	default:
		return "", false
	}
	*usedHandles = append(*usedHandles, idx)
	if hk.tag == "generic" {
		if nullable {
			return fmt.Sprintf("%s::take_nullable(&handle_defs[%d])", utilCrate, idx), true
		}
		return fmt.Sprintf("%s::take_handle(&handle_defs[%d])", utilCrate, idx), true
	}
	inner := fmt.Sprintf("%s::take_typed(&handle_defs[%d])", utilCrate, idx)
	if nullable {
		return "Some(" + inner + ")", true
	}
	return inner, true
}

func extractByteSlice(vals []ir.Value) ([]byte, bool) {
	out := make([]byte, len(vals))
	for i, v := range vals {
		switch x := v.(type) {
		case uint64:
			out[i] = byte(x)
		case int64:
			out[i] = byte(x)
		default:
			return nil, false
		}
	}
	return out, true
}

func recordFieldMap(r ir.Record) map[string]ir.Value {
	m := make(map[string]ir.Value, len(r.Fields))
	for _, f := range r.Fields {
		if f.Key.IsKnown() {
			m[f.Key.Name] = f.Value
		}
	}
	return m
}

func (b *codeBuilder) emitDecodedRecordBinding(c *schemaCtx, dr ir.DecodedRecord, usedHandles *[]int) (string, bool) {
	if !c.decodeOnlyDecls[dr.Type] && !c.structMethods[dr.Type] {
		return "", false
	}
	ws := c.wrapShort(dr.Type)
	ord := ordinalConstName("Check" + ws)
	msgVar := b.fresh("dr_msg")
	hVar := b.fresh("dr_handles")
	b.stmt("let %s = %s::AlignedBytes::from_v2_msg(0, 0, %s::%s, &%s::decode_hex(%q));",
		msgVar, utilCrate, bindingsCrate, ord, utilCrate, hex.EncodeToString(dr.Encoding.Bytes))
	hIdxs := make([]string, len(dr.Encoding.Handles))
	for i, h := range dr.Encoding.Handles {
		idx := int(h)
		hIdxs[i] = strconv.Itoa(idx)
		*usedHandles = append(*usedHandles, idx)
	}
	b.stmt("let mut %s = %s::select_handle_infos(&handle_defs, &[%s]);", hVar, utilCrate, strings.Join(hIdxs, ", "))
	b.deferStmt("%s::close_handle_infos(&mut %s);", utilCrate, hVar)
	b.deferStmt("drop(%s);", msgVar)
	valVar := b.fresh("dr_val")
	variant := variantIdent("Check" + ws)
	b.stmt("let Some(%s::ConformanceRequest::%s { payload: %s, .. }) = %s::decode_conformance_request(decode_chan.as_handle_ref(), %s.as_slice(), &mut %s) else { panic!(\"decode(%s) failed\"); };",
		bindingsCrate, variant, valVar, bindingsCrate, msgVar, hVar, dr.Type)
	return valVar, true
}

func (b *codeBuilder) emitDecodedRecordPersist(c *schemaCtx, dr ir.DecodedRecord) (string, bool) {
	if len(dr.Encoding.Handles) > 0 {
		return "", false
	}
	var fq string
	if s := c.structsByShort[dr.Type]; s != nil {
		fq = string(s.Name)
	} else if t := c.tablesByShort[dr.Type]; t != nil {
		fq = string(t.Name)
	} else if u := c.unionsByShort[dr.Type]; u != nil {
		fq = string(u.Name)
	} else {
		return "", false
	}
	if !c.isPersistableDecl(fq) || c.persistDeclNeedsDistinctView(fq) {
		return "", false
	}
	msgVar := b.fresh("dr_pmsg")
	valVar := b.fresh("dr_pval")
	b.stmt("let %s = %s::AlignedBytes::from_persisted(&%s::decode_hex(%q));",
		msgVar, utilCrate, utilCrate, hex.EncodeToString(dr.Encoding.Bytes))
	b.stmt("let %s = %s::unpersist_%s(%s.as_slice()).unwrap_or_else(|e| panic!(\"unpersist decode(%s) failed: {}\", e.into_raw()));",
		valVar, persistCrate, toSnakeCase(dr.Type), msgVar, dr.Type)
	return valVar, true
}

// emitWireViewExpr builds a Rust expression of the `Types` (`wireView`) type for `t`.
func (b *codeBuilder) emitWireViewExpr(c *schemaCtx, t fidlgen.Type, val ir.Value, usedHandles *[]int) (string, bool) {
	st := c.classifyServer(t)
	if st.kind == srvRaw {
		return "", false
	}
	switch st.kind {
	case srvPrim:
		return b.emitPrimExpr(st.primSub, val)
	case srvEnum:
		return b.emitEnumExpr(bindingsCrate, c.enumsByFQ[st.declFQ], val)
	case srvBits:
		return b.emitBitsExpr(bindingsCrate, c.bitsByFQ[st.declFQ], val)
	case srvHandle:
		return b.emitHandleExpr(st.hk, st.nullable, val, usedHandles)
	case srvString:
		if val == nil {
			return "None", st.nullable
		}
		sv, ok := val.(string)
		if !ok || !utf8.ValidString(sv) {
			return "", false
		}
		expr := b.emitStrExpr(sv)
		if st.nullable {
			return "Some(" + expr + ")", true
		}
		return expr, true
	case srvBytes:
		if val == nil {
			return "None", st.nullable
		}
		vs, ok := val.([]ir.Value)
		if !ok {
			return "", false
		}
		raw, ok := extractByteSlice(vs)
		if !ok {
			return "", false
		}
		expr := b.emitBytesExpr(raw)
		if st.nullable {
			return "Some(" + expr + ")", true
		}
		return expr, true
	case srvBoolVec:
		if val == nil {
			return "None", st.nullable
		}
		vs, ok := val.([]ir.Value)
		if !ok {
			return "", false
		}
		elems := make([]string, len(vs))
		for i, ev := range vs {
			e, ok := b.emitPrimExpr(fidlgen.Bool, ev)
			if !ok {
				return "", false
			}
			elems[i] = e
		}
		sl := b.fresh("bv")
		b.stmt("let %s: [bool; %d] = [%s];", sl, len(elems), strings.Join(elems, ", "))
		expr := fmt.Sprintf("vx_fidl_codec::vec_views::BoolVec::from_slice(&%s)", sl)
		if st.nullable {
			return "Some(" + expr + ")", true
		}
		return expr, true
	case srvScalarVec:
		if val == nil {
			return "None", st.nullable
		}
		vs, ok := val.([]ir.Value)
		if !ok {
			return "", false
		}
		elems := make([]string, len(vs))
		var elemTy string
		if st.elemIsEnum {
			elemTy = fmt.Sprintf("%s::%s", bindingsCrate, st.rsName)
		} else if st.elemIsBits {
			elemTy = fmt.Sprintf("%s::%s", bindingsCrate, st.rsName)
		} else {
			elemTy, _, _ = primRustName(st.elemPrimSub)
		}
		for i, ev := range vs {
			e, ok := b.emitWireViewExpr(c, st.elemIRType, ev, usedHandles)
			if !ok {
				return "", false
			}
			elems[i] = e
		}
		sl := b.fresh("sv")
		b.stmt("let %s: [%s; %d] = [%s];", sl, elemTy, len(elems), strings.Join(elems, ", "))
		expr := fmt.Sprintf("vx_fidl_codec::vec_views::ScalarVec::from_slice(&%s)", sl)
		if st.nullable {
			return "Some(" + expr + ")", true
		}
		return expr, true
	case srvStringVec:
		if val == nil {
			return "None", st.nullable
		}
		vs, ok := val.([]ir.Value)
		if !ok {
			return "", false
		}
		elems := make([]string, len(vs))
		for i, ev := range vs {
			e, ok := b.emitWireViewExpr(c, *t.ElementType, ev, usedHandles)
			if !ok {
				return "", false
			}
			elems[i] = e
		}
		sl := b.fresh("strv")
		view := "StringVec"
		elTy := "&str"
		if st.elemNullable {
			view = "OptStringVec"
			elTy = "Option<&str>"
		}
		b.stmt("let %s: [%s; %d] = [%s];", sl, elTy, len(elems), strings.Join(elems, ", "))
		expr := fmt.Sprintf("vx_fidl_codec::vec_views::%s::from_slice(&%s)", view, sl)
		if st.nullable {
			return "Some(" + expr + ")", true
		}
		return expr, true
	case srvHandleVec:
		if val == nil {
			return "None", st.nullable
		}
		sl, ok := b.emitHandleVecSlice(st, val, usedHandles)
		if !ok {
			return "", false
		}
		var vname string
		if st.arrayLen > 0 {
			vname = st.hk.arrayVecTypeName(st.elemNullable, st.arrayLen)
		} else {
			vname = st.hk.vecTypeName(st.elemNullable)
		}
		expr := fmt.Sprintf("%s::%s::from_slice(&mut %s)", bindingsCrate, vname, sl)
		if st.nullable {
			return "Some(" + expr + ")", true
		}
		return expr, true
	case srvCompoundVec:
		if val == nil {
			return "None", st.nullable
		}
		sl, isMut, ok := b.emitCompoundVecSlice(c, st, val, usedHandles)
		if !ok {
			return "", false
		}
		vname := compoundVecTypeName(st.rsName, st.elemNullable)
		ref := "&" + sl
		if isMut {
			ref = "&mut " + sl
		}
		expr := fmt.Sprintf("%s::%s::from_slice(%s)", bindingsCrate, vname, ref)
		if st.nullable {
			return "Some(" + expr + ")", true
		}
		return expr, true
	case srvByteArray:
		vs, ok := val.([]ir.Value)
		if !ok || len(vs) != st.arrayLen {
			return "", false
		}
		raw, ok := extractByteSlice(vs)
		if !ok {
			return "", false
		}
		arr := b.fresh("barr")
		if st.arrayLen <= 32 {
			b.stmt("let %s: [u8; %d] = %s::decode_hex(%q).try_into().unwrap();",
				arr, st.arrayLen, utilCrate, hex.EncodeToString(raw))
			return arr, true
		}
		b.stmt("let %s: Box<[u8; %d]> = %s::decode_hex(%q).into_boxed_slice().try_into().unwrap();",
			arr, st.arrayLen, utilCrate, hex.EncodeToString(raw))
		return "&*" + arr, true
	case srvArray:
		vs, ok := val.([]ir.Value)
		if !ok || len(vs) != st.arrayLen {
			return "", false
		}
		elems := make([]string, len(vs))
		for i, ev := range vs {
			e, ok := b.emitWireViewExpr(c, *t.ElementType, ev, usedHandles)
			if !ok {
				return "", false
			}
			elems[i] = e
		}
		arr := b.fresh("arr")
		b.stmt("let %s = [%s];", arr, strings.Join(elems, ", "))
		return arr, true
	case srvStruct, srvBox:
		if val == nil {
			return "None", st.kind == srvBox
		}
		rec, ok := val.(ir.Record)
		if !ok {
			return "", false
		}
		expr, ok := b.emitStructLit(c, bindingsCrate, c.structsByFQ[st.declFQ], rec, false, usedHandles)
		if !ok {
			return "", false
		}
		if st.kind == srvBox {
			return "Some(" + expr + ")", true
		}
		return expr, true
	case srvTable:
		if dr, ok := val.(ir.DecodedRecord); ok {
			return b.emitDecodedRecordBinding(c, dr, usedHandles)
		}
		rec, ok := val.(ir.Record)
		if !ok {
			return "", false
		}
		return b.emitTableLit(c, bindingsCrate, c.tablesByFQ[st.declFQ], rec, false, usedHandles)
	case srvUnion:
		if val == nil {
			return "None", st.nullable
		}
		if dr, ok := val.(ir.DecodedRecord); ok {
			expr, ok := b.emitDecodedRecordBinding(c, dr, usedHandles)
			if !ok {
				return "", false
			}
			if st.nullable {
				return "Some(" + expr + ")", true
			}
			return expr, true
		}
		rec, ok := val.(ir.Record)
		if !ok {
			return "", false
		}
		expr, ok := b.emitUnionLit(c, bindingsCrate, c.unionsByFQ[st.declFQ], rec, false, usedHandles)
		if !ok {
			return "", false
		}
		if st.nullable {
			return "Some(" + expr + ")", true
		}
		return expr, true
	default:
		return "", false
	}
}

func (b *codeBuilder) emitHandleVecSlice(st serverType, val ir.Value, usedHandles *[]int) (string, bool) {
	vs, ok := val.([]ir.Value)
	if !ok {
		return "", false
	}
	elems := make([]string, len(vs))
	innerTy := st.hk.rustType(bindingsCrate, st.elemNullable)
	if st.arrayLen > 0 {
		innerTy = fmt.Sprintf("[%s; %d]", innerTy, st.arrayLen)
		for i, ev := range vs {
			sub, ok := ev.([]ir.Value)
			if !ok || len(sub) != st.arrayLen {
				return "", false
			}
			ae := make([]string, len(sub))
			for j, sev := range sub {
				e, ok := b.emitHandleExpr(st.hk, st.elemNullable, sev, usedHandles)
				if !ok {
					return "", false
				}
				ae[j] = e
			}
			elems[i] = fmt.Sprintf("Some([%s])", strings.Join(ae, ", "))
		}
	} else {
		for i, ev := range vs {
			e, ok := b.emitHandleExpr(st.hk, st.elemNullable, ev, usedHandles)
			if !ok {
				return "", false
			}
			elems[i] = "Some(" + e + ")"
		}
	}
	sl := b.fresh("hv")
	b.stmt("let mut %s: [Option<%s>; %d] = [%s];", sl, innerTy, len(elems), strings.Join(elems, ", "))
	return sl, true
}

func (b *codeBuilder) emitCompoundVecSlice(c *schemaCtx, st serverType, val ir.Value, usedHandles *[]int) (string, bool, bool) {
	vs, ok := val.([]ir.Value)
	if !ok {
		return "", false, false
	}
	elems := make([]string, len(vs))
	for i, ev := range vs {
		e, ok := b.emitWireViewExpr(c, st.elemIRType, ev, usedHandles)
		if !ok {
			return "", false, false
		}
		if st.elemHasHandles {
			elems[i] = "Some(" + e + ")"
		} else {
			elems[i] = e
		}
	}
	baseTy := fmt.Sprintf("%s::%s", bindingsCrate, st.rsName)
	if st.elemBorrows {
		baseTy += "<'_>"
	}
	if st.elemNullable {
		baseTy = "Option<" + baseTy + ">"
	}
	sl := b.fresh("cv")
	if st.elemHasHandles {
		b.stmt("let mut %s: [Option<%s>; %d] = [%s];", sl, baseTy, len(elems), strings.Join(elems, ", "))
		return sl, true, true
	}
	b.stmt("let %s: [%s; %d] = [%s];", sl, baseTy, len(elems), strings.Join(elems, ", "))
	return sl, false, true
}

func (b *codeBuilder) emitStructLit(c *schemaCtx, crate string, s *fidlgen.Struct, rec ir.Record, isPersist bool, usedHandles *[]int) (string, bool) {
	rs := typeIdent(string(s.Name))
	if len(s.Members) == 0 {
		return fmt.Sprintf("%s::%s", crate, rs), true
	}
	fmap := recordFieldMap(rec)
	parts := make([]string, len(s.Members))
	for i, m := range s.Members {
		mv := fmap[string(m.Name)]
		var expr string
		var ok bool
		if isPersist {
			expr, ok = b.emitPersistExpr(c, m.Type, mv)
		} else {
			expr, ok = b.emitWireViewExpr(c, m.Type, mv, usedHandles)
		}
		if !ok {
			return "", false
		}
		parts[i] = fmt.Sprintf("%s: %s", fieldIdent(string(m.Name)), expr)
	}
	return fmt.Sprintf("%s::%s { %s }", crate, rs, strings.Join(parts, ", ")), true
}

func (b *codeBuilder) emitTableLit(c *schemaCtx, crate string, tb *fidlgen.Table, rec ir.Record, isPersist bool, usedHandles *[]int) (string, bool) {
	rs := typeIdent(string(tb.Name))
	for _, f := range rec.Fields {
		if f.Key.IsUnknown() {
			return "", false
		}
	}
	fmap := recordFieldMap(rec)
	members := sortedTableMembers(tb)
	var parts []string
	for _, m := range members {
		mv, present := fmap[string(m.Name)]
		if !present || mv == nil {
			continue
		}
		var expr string
		var ok bool
		if isPersist {
			expr, ok = b.emitPersistExpr(c, m.Type, mv)
		} else {
			expr, ok = b.emitWireViewExpr(c, m.Type, mv, usedHandles)
		}
		if !ok {
			return "", false
		}
		parts = append(parts, fmt.Sprintf("%s: Some(%s)", fieldIdent(string(m.Name)), expr))
	}
	if len(parts) == 0 {
		return fmt.Sprintf("%s::%s::EMPTY", crate, rs), true
	}
	if len(parts) == len(members) {
		return fmt.Sprintf("%s::%s { %s }", crate, rs, strings.Join(parts, ", ")), true
	}
	return fmt.Sprintf("%s::%s { %s, ..%s::%s::EMPTY }", crate, rs, strings.Join(parts, ", "), crate, rs), true
}

func (b *codeBuilder) emitUnionLit(c *schemaCtx, crate string, u *fidlgen.Union, rec ir.Record, isPersist bool, usedHandles *[]int) (string, bool) {
	rs := typeIdent(string(u.Name))
	if len(rec.Fields) != 1 {
		return "", false
	}
	f := rec.Fields[0]
	if f.Key.IsUnknown() {
		if u.IsStrict() {
			return "", false
		}
		return fmt.Sprintf("%s::%s::%s { ordinal: %du64 }", crate, rs, unknownVariantName(u), f.Key.UnknownOrdinal), true
	}
	for _, m := range u.Members {
		if string(m.Name) == f.Key.Name {
			var expr string
			var ok bool
			if isPersist {
				expr, ok = b.emitPersistExpr(c, m.Type, f.Value)
			} else {
				expr, ok = b.emitWireViewExpr(c, m.Type, f.Value, usedHandles)
			}
			if !ok {
				return "", false
			}
			return fmt.Sprintf("%s::%s::%s(%s)", crate, rs, variantIdent(string(m.Name)), expr), true
		}
	}
	return "", false
}

// emitServerParam emits an argument matching `ServerType.paramTy`.
func (b *codeBuilder) emitServerParam(c *schemaCtx, st serverType, val ir.Value, usedHandles *[]int) (string, bool) {
	switch st.kind {
	case srvRaw:
		return "", false
	case srvPrim, srvEnum, srvBits, srvHandle, srvString, srvBytes, srvByteArray:
		return b.emitWireViewExpr(c, st.irType, val, usedHandles)
	case srvBoolVec:
		if val == nil {
			return "None", st.nullable
		}
		vs, ok := val.([]ir.Value)
		if !ok {
			return "", false
		}
		elems := make([]string, len(vs))
		for i, ev := range vs {
			e, ok := b.emitPrimExpr(fidlgen.Bool, ev)
			if !ok {
				return "", false
			}
			elems[i] = e
		}
		sl := b.fresh("pbv")
		b.stmt("let %s: [bool; %d] = [%s];", sl, len(elems), strings.Join(elems, ", "))
		if st.nullable {
			return "Some(" + sl + ".as_slice())", true
		}
		return sl + ".as_slice()", true
	case srvScalarVec:
		if val == nil {
			return "None", st.nullable
		}
		vs, ok := val.([]ir.Value)
		if !ok {
			return "", false
		}
		var elemTy string
		if st.elemIsEnum || st.elemIsBits {
			elemTy = fmt.Sprintf("%s::%s", bindingsCrate, st.rsName)
		} else {
			elemTy, _, _ = primRustName(st.elemPrimSub)
		}
		elems := make([]string, len(vs))
		for i, ev := range vs {
			e, ok := b.emitWireViewExpr(c, st.elemIRType, ev, usedHandles)
			if !ok {
				return "", false
			}
			elems[i] = e
		}
		sl := b.fresh("psv")
		b.stmt("let %s: [%s; %d] = [%s];", sl, elemTy, len(elems), strings.Join(elems, ", "))
		if st.nullable {
			return "Some(" + sl + ".as_slice())", true
		}
		return sl + ".as_slice()", true
	case srvStringVec:
		if val == nil {
			return "None", st.nullable
		}
		vs, ok := val.([]ir.Value)
		if !ok {
			return "", false
		}
		elems := make([]string, len(vs))
		for i, ev := range vs {
			e, ok := b.emitWireViewExpr(c, *st.irType.ElementType, ev, usedHandles)
			if !ok {
				return "", false
			}
			elems[i] = e
		}
		elTy := "&str"
		if st.elemNullable {
			elTy = "Option<&str>"
		}
		sl := b.fresh("pstrv")
		b.stmt("let %s: [%s; %d] = [%s];", sl, elTy, len(elems), strings.Join(elems, ", "))
		if st.nullable {
			return "Some(" + sl + ".as_slice())", true
		}
		return sl + ".as_slice()", true
	case srvHandleVec:
		if val == nil {
			return "None", st.nullable
		}
		sl, ok := b.emitHandleVecSlice(st, val, usedHandles)
		if !ok {
			return "", false
		}
		if st.nullable {
			return "Some(" + sl + ".as_mut_slice())", true
		}
		return sl + ".as_mut_slice()", true
	case srvCompoundVec:
		if val == nil {
			return "None", st.nullable
		}
		sl, isMut, ok := b.emitCompoundVecSlice(c, st, val, usedHandles)
		if !ok {
			return "", false
		}
		ref := sl + ".as_slice()"
		if isMut {
			ref = sl + ".as_mut_slice()"
		}
		if st.nullable {
			return "Some(" + ref + ")", true
		}
		return ref, true
	case srvArray:
		vs, ok := val.([]ir.Value)
		if !ok || len(vs) != st.arrayLen {
			return "", false
		}
		elems := make([]string, len(vs))
		for i, ev := range vs {
			e, ok := b.emitServerParam(c, *st.elem, ev, usedHandles)
			if !ok {
				return "", false
			}
			elems[i] = e
		}
		arr := b.fresh("parr")
		if st.elem.hasHandles {
			b.stmt("let %s = [%s];", arr, strings.Join(elems, ", "))
			return arr, true
		}
		b.stmt("let %s = [%s];", arr, strings.Join(elems, ", "))
		return "&" + arr, true
	case srvStruct, srvTable:
		expr, ok := b.emitWireViewExpr(c, st.irType, val, usedHandles)
		if !ok {
			return "", false
		}
		if st.hasHandles {
			return expr, true
		}
		v := b.fresh("pv")
		b.stmt("let %s = %s;", v, expr)
		return "&" + v, true
	case srvBox, srvUnion:
		if val == nil {
			return "None", st.kind == srvBox || st.nullable
		}
		nonNull := st.irType
		nonNull.Nullable = false
		expr, ok := b.emitWireViewExpr(c, nonNull, val, usedHandles)
		if !ok {
			return "", false
		}
		if !st.hasHandles {
			v := b.fresh("pv")
			b.stmt("let %s = %s;", v, expr)
			expr = "&" + v
		}
		if st.kind == srvBox || st.nullable {
			return "Some(" + expr + ")", true
		}
		return expr, true
	default:
		return "", false
	}
}

// emitAsyncParam emits an argument matching `AsyncTy.paramRustTy`.
func (b *codeBuilder) emitAsyncParam(c *schemaCtx, at asyncType, val ir.Value, usedHandles *[]int) (string, bool) {
	switch at.kind {
	case asyncRaw:
		return "", false
	case asyncUnion:
		// AsyncClient always passes unions by value even when !hasHandles.
		return b.emitWireViewExpr(c, at.irType, val, usedHandles)
	case asyncTable:
		expr, ok := b.emitWireViewExpr(c, at.irType, val, usedHandles)
		if !ok {
			return "", false
		}
		if at.hasHandles {
			return expr, true
		}
		v := b.fresh("at")
		b.stmt("let %s = %s;", v, expr)
		return "&" + v, true
	case asyncStructVec:
		if val == nil {
			return "None", at.nullable
		}
		vs, ok := val.([]ir.Value)
		if !ok {
			return "", false
		}
		elems := make([]string, len(vs))
		for i, ev := range vs {
			e, ok := b.emitWireViewExpr(c, *at.irType.ElementType, ev, usedHandles)
			if !ok {
				return "", false
			}
			elems[i] = e
		}
		sl := b.fresh("asv")
		elTy := fmt.Sprintf("%s::%s", bindingsCrate, at.rsName)
		if simpleStructBorrows(c.structsByFQ[at.declFQ]) {
			elTy += "<'_>"
		}
		b.stmt("let %s: [%s; %d] = [%s];", sl, elTy, len(elems), strings.Join(elems, ", "))
		if at.nullable {
			return "Some(&" + sl + ")", true
		}
		return "&" + sl, true
	default:
		return b.emitServerParam(c, c.classifyServer(at.irType), val, usedHandles)
	}
}

// emitSyncParam emits an argument matching `SyncType.paramTy`.
func (b *codeBuilder) emitSyncParam(c *schemaCtx, st syncType, val ir.Value, usedHandles *[]int) (string, bool) {
	switch st.kind {
	case syncRaw:
		return "", false
	case syncStruct, syncUnion:
		// SyncClient passes structs and unions by value.
		return b.emitWireViewExpr(c, st.irType, val, usedHandles)
	case syncTable:
		expr, ok := b.emitWireViewExpr(c, st.irType, val, usedHandles)
		if !ok {
			return "", false
		}
		if st.hasHandles {
			return expr, true
		}
		v := b.fresh("st")
		b.stmt("let %s = %s;", v, expr)
		return "&" + v, true
	case syncStructVec:
		if val == nil {
			return "None", st.nullable
		}
		vs, ok := val.([]ir.Value)
		if !ok {
			return "", false
		}
		elems := make([]string, len(vs))
		for i, ev := range vs {
			e, ok := b.emitWireViewExpr(c, *st.irType.ElementType, ev, usedHandles)
			if !ok {
				return "", false
			}
			elems[i] = e
		}
		sl := b.fresh("ssv")
		elTy := fmt.Sprintf("%s::%s", bindingsCrate, st.rsName)
		if simpleStructBorrows(c.structsByFQ[st.declFQ]) {
			elTy += "<'_>"
		}
		b.stmt("let %s: [%s; %d] = [%s];", sl, elTy, len(elems), strings.Join(elems, ", "))
		if st.nullable {
			return "Some(&" + sl + ")", true
		}
		return "&" + sl, true
	default:
		return b.emitServerParam(c, c.classifyServer(st.irType), val, usedHandles)
	}
}

// emitPersistExpr builds a Rust expression of the standalone `sliceOwned` `persist` type.
func (b *codeBuilder) emitPersistExpr(c *schemaCtx, t fidlgen.Type, val ir.Value) (string, bool) {
	var noHandles []int
	switch t.Kind {
	case fidlgen.PrimitiveType:
		return b.emitPrimExpr(t.PrimitiveSubtype, val)
	case fidlgen.StringType:
		if val == nil {
			return "None", t.Nullable
		}
		sv, ok := val.(string)
		if !ok || !utf8.ValidString(sv) {
			return "", false
		}
		expr := b.emitStrExpr(sv)
		if t.Nullable {
			return "Some(" + expr + ")", true
		}
		return expr, true
	case fidlgen.VectorType:
		if val == nil {
			return "None", t.Nullable
		}
		vs, ok := val.([]ir.Value)
		if !ok {
			return "", false
		}
		el := *t.ElementType
		if el.Kind == fidlgen.PrimitiveType && el.PrimitiveSubtype == fidlgen.Uint8 {
			raw, ok := extractByteSlice(vs)
			if !ok {
				return "", false
			}
			expr := b.emitBytesExpr(raw)
			if t.Nullable {
				return "Some(" + expr + ")", true
			}
			return expr, true
		}
		elems := make([]string, len(vs))
		for i, ev := range vs {
			e, ok := b.emitPersistExpr(c, el, ev)
			if !ok {
				return "", false
			}
			elems[i] = e
		}
		var elTy string
		if el.Kind == fidlgen.PrimitiveType {
			elTy, _, _ = primRustName(el.PrimitiveSubtype)
		} else if el.Kind == fidlgen.StringType {
			if el.Nullable {
				elTy = "Option<&str>"
			} else {
				elTy = "&str"
			}
		} else {
			return "", false
		}
		sl := b.fresh("pv")
		b.stmt("let %s: [%s; %d] = [%s];", sl, elTy, len(elems), strings.Join(elems, ", "))
		if t.Nullable {
			return "Some(&" + sl + ")", true
		}
		return "&" + sl, true
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if e := c.enumsByFQ[fq]; e != nil {
			return b.emitEnumExpr(persistCrate, e, val)
		}
		if bi := c.bitsByFQ[fq]; bi != nil {
			return b.emitBitsExpr(persistCrate, bi, val)
		}
		if s := c.structsByFQ[fq]; s != nil {
			if val == nil {
				return "None", t.Nullable
			}
			if dr, ok := val.(ir.DecodedRecord); ok {
				expr, ok := b.emitDecodedRecordPersist(c, dr)
				if !ok {
					return "", false
				}
				if t.Nullable {
					return "Some(" + expr + ")", true
				}
				return expr, true
			}
			rec, ok := val.(ir.Record)
			if !ok {
				return "", false
			}
			expr, ok := b.emitStructLit(c, persistCrate, s, rec, true, &noHandles)
			if !ok {
				return "", false
			}
			if t.Nullable {
				return "Some(" + expr + ")", true
			}
			return expr, true
		}
		if tb := c.tablesByFQ[fq]; tb != nil {
			if dr, ok := val.(ir.DecodedRecord); ok {
				return b.emitDecodedRecordPersist(c, dr)
			}
			rec, ok := val.(ir.Record)
			if !ok {
				return "", false
			}
			return b.emitTableLit(c, persistCrate, tb, rec, true, &noHandles)
		}
		if u := c.unionsByFQ[fq]; u != nil {
			if val == nil {
				return "None", t.Nullable
			}
			if dr, ok := val.(ir.DecodedRecord); ok {
				expr, ok := b.emitDecodedRecordPersist(c, dr)
				if !ok {
					return "", false
				}
				if t.Nullable {
					return "Some(" + expr + ")", true
				}
				return expr, true
			}
			rec, ok := val.(ir.Record)
			if !ok {
				return "", false
			}
			expr, ok := b.emitUnionLit(c, persistCrate, u, rec, true, &noHandles)
			if !ok {
				return "", false
			}
			if t.Nullable {
				return "Some(" + expr + ")", true
			}
			return expr, true
		}
		return "", false
	default:
		return "", false
	}
}
