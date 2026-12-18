// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package rust_curry

import (
	"encoding/binary"
	"fmt"
	"math"
	"strings"

	"go.fuchsia.dev/fuchsia/tools/fidl/gidl/lib/ir"
	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgen"
)

// emitHandleCheck verifies a decoded handle (or Option<handle>) against `val`.
func (b *codeBuilder) emitHandleCheck(expr string, hk handleKind, nullable bool, schemaObj, schemaRights uint32, val ir.Value, ctx string) {
	if val == nil {
		if hk.tag == "generic" {
			b.stmt("assert!(%s.is_invalid(), %q);", expr, ctx+": expected invalid NullableHandle")
		} else {
			b.stmt("assert!(%s.is_none(), %q);", expr, ctx+": expected None handle")
		}
		return
	}
	var idx int
	wantObj := schemaObj
	wantRights := schemaRights
	switch v := val.(type) {
	case ir.Handle:
		idx = int(v)
	case ir.RestrictedHandle:
		idx = int(v.Handle)
		if v.Type != 0 {
			wantObj = uint32(v.Type)
		}
		wantRights = uint32(v.Rights)
	default:
		b.stmt("panic!(%q);", fmt.Sprintf("%s: unexpected handle value %T", ctx, val))
		return
	}
	rawExpr := expr
	if nullable && hk.isOptWhenNullable() {
		hv := b.fresh("h")
		b.stmt("let Some(%s) = %s else { panic!(%q); };", hv, expr, ctx+": expected Some handle")
		rawExpr = hv
	}
	b.stmt("%s::assert_handle_eq(%s::raw_of(&%s), &handle_defs[%d], %du32, 0x%08xu32, &mut seen_raws, %q);",
		utilCrate, utilCrate, rawExpr, idx, wantObj, wantRights, ctx)
}

func (b *codeBuilder) emitPrimCheck(expr string, sub fidlgen.PrimitiveSubtype, val ir.Value, ctx string) {
	want, ok := b.emitPrimExpr(sub, val)
	if !ok {
		b.stmt("panic!(%q);", fmt.Sprintf("%s: unsupported prim %s %T", ctx, sub, val))
		return
	}
	if sub == fidlgen.Float32 || sub == fidlgen.Float64 {
		b.stmt("assert_eq!((%s).to_bits(), (%s).to_bits(), %q);", expr, want, ctx)
		return
	}
	b.stmt("assert_eq!(%s, %s, %q);", expr, want, ctx)
}

func (b *codeBuilder) emitEnumCheck(crate string, expr string, e *fidlgen.Enum, val ir.Value, ctx string) {
	if e.IsStrict() {
		want, ok := b.emitEnumExpr(crate, e, val)
		if !ok {
			b.stmt("panic!(%q);", fmt.Sprintf("%s: unknown strict enum %s", ctx, e.Name))
			return
		}
		b.stmt("assert_eq!((%s).into_raw(), (%s).into_raw(), %q);", expr, want, ctx)
		return
	}
	raw, ok := b.emitPrimExpr(e.Type, val)
	if !ok {
		b.stmt("panic!(%q);", fmt.Sprintf("%s: bad flexible enum %s", ctx, e.Name))
		return
	}
	b.stmt("assert_eq!((%s).into_raw(), %s, %q);", expr, raw, ctx)
}

func (b *codeBuilder) emitBitsCheck(expr string, bi *fidlgen.Bits, val ir.Value, ctx string) {
	raw, ok := b.emitPrimExpr(bi.Type.PrimitiveSubtype, val)
	if !ok {
		b.stmt("panic!(%q);", fmt.Sprintf("%s: bad bits %s", ctx, bi.Name))
		return
	}
	b.stmt("assert_eq!((%s).bits(), %s, %q);", expr, raw, ctx)
}

func (b *codeBuilder) emitStrCheck(expr string, nullable bool, val ir.Value, ctx string) {
	if val == nil {
		b.stmt("assert!(%s.is_none(), %q);", expr, ctx+": expected None string")
		return
	}
	want := b.emitStrExpr(val.(string))
	if nullable {
		b.stmt("assert_eq!(%s, Some(%s), %q);", expr, want, ctx)
	} else {
		b.stmt("assert_eq!(%s, %s, %q);", expr, want, ctx)
	}
}

func (b *codeBuilder) emitBytesCheck(expr string, nullable bool, val ir.Value, ctx string) {
	if val == nil {
		b.stmt("assert!(%s.is_none(), %q);", expr, ctx+": expected None bytes")
		return
	}
	raw, ok := extractByteSlice(val.([]ir.Value))
	if !ok {
		b.stmt("panic!(%q);", ctx+": invalid byte vector")
		return
	}
	want := b.emitBytesExpr(raw)
	if nullable {
		b.stmt("assert_eq!(%s, Some(%s), %q);", expr, want, ctx)
	} else {
		b.stmt("assert_eq!(%s, %s, %q);", expr, want, ctx)
	}
}

// emitServerCheck checks a decoded `Types` (`wireView`) or `ConformanceRequest` field value.
func (b *codeBuilder) emitServerCheck(c *schemaCtx, expr string, st serverType, val ir.Value, ctx string, topLevelMsgVar string, expectedOff int, oolVar string) {
	switch st.kind {
	case srvRaw:
		ev := b.fresh("ev")
		b.stmt("let %s = %s;", ev, expr)
		if topLevelMsgVar != "" {
			b.stmt("assert_eq!(%s.msg(), %s, %q);", ev, topLevelMsgVar, ctx+": EncodedView.msg mismatch")
		}
		if expectedOff >= 0 {
			b.stmt("assert_eq!(%s.offset(), %dusize, %q);", ev, expectedOff, ctx+": EncodedView.offset mismatch")
		}
		if oolVar != "" {
			b.emitWireValueCheck(c, ev+".msg()", ev+".offset()", oolVar, st.irType, val, ctx)
		}
	case srvPrim:
		b.emitPrimCheck(expr, st.primSub, val, ctx)
	case srvEnum:
		b.emitEnumCheck(bindingsCrate, expr, c.enumsByFQ[st.declFQ], val, ctx)
	case srvBits:
		b.emitBitsCheck(expr, c.bitsByFQ[st.declFQ], val, ctx)
	case srvHandle:
		b.emitHandleCheck(expr, st.hk, st.nullable, st.objType, st.rights, val, ctx)
	case srvString:
		b.emitStrCheck(expr, st.nullable, val, ctx)
	case srvBytes:
		b.emitBytesCheck(expr, st.nullable, val, ctx)
	case srvBoolVec, srvScalarVec, srvStringVec, srvHandleVec, srvCompoundVec:
		if val == nil {
			b.stmt("assert!(%s.is_none(), %q);", expr, ctx+": expected None vector")
			return
		}
		vs := val.([]ir.Value)
		vv := b.fresh("vv")
		if st.nullable {
			b.stmt("let Some(mut %s) = %s else { panic!(%q); };", vv, expr, ctx+": expected Some vector")
		} else {
			b.stmt("let mut %s = %s;", vv, expr)
		}
		b.stmt("assert_eq!(%s.len(), %dusize, %q);", vv, len(vs), ctx+": vec len mismatch")
		for i, ev := range vs {
			el := b.fresh("el")
			b.stmt("let Some(%s) = %s.next() else { panic!(%q); };", el, vv, fmt.Sprintf("%s[%d]: missing element", ctx, i))
			ectx := fmt.Sprintf("%s[%d]", ctx, i)
			switch st.kind {
			case srvBoolVec:
				b.emitPrimCheck(el, fidlgen.Bool, ev, ectx)
			case srvScalarVec:
				if st.elemIsEnum {
					b.emitEnumCheck(bindingsCrate, el, c.enumsByFQ[st.declFQ], ev, ectx)
				} else if st.elemIsBits {
					b.emitBitsCheck(el, c.bitsByFQ[st.declFQ], ev, ectx)
				} else {
					b.emitPrimCheck(el, st.elemPrimSub, ev, ectx)
				}
			case srvStringVec:
				b.emitStrCheck(el, st.elemNullable, ev, ectx)
			case srvHandleVec:
				if st.arrayLen > 0 {
					av := b.fresh("ha")
					b.stmt("let [%s] = %s;", func() string {
						names := make([]string, st.arrayLen)
						for j := 0; j < st.arrayLen; j++ {
							names[j] = fmt.Sprintf("%s_%d", av, j)
						}
						return strings.Join(names, ", ")
					}(), el)
					sub := ev.([]ir.Value)
					for j, sev := range sub {
						b.emitHandleCheck(fmt.Sprintf("%s_%d", av, j), st.hk, st.elemNullable, st.objType, st.rights, sev, fmt.Sprintf("%s[%d]", ectx, j))
					}
				} else {
					b.emitHandleCheck(el, st.hk, st.elemNullable, st.objType, st.rights, ev, ectx)
				}
			case srvCompoundVec:
				b.emitServerCheck(c, el, c.classifyServer(st.elemIRType), ev, ectx, topLevelMsgVar, -1, "")
			}
		}
		b.stmt("assert!(%s.next().is_none(), %q);", vv, ctx+": trailing vec element")
	case srvByteArray:
		raw, ok := extractByteSlice(val.([]ir.Value))
		if !ok {
			b.stmt("panic!(%q);", ctx+": invalid byte array")
			return
		}
		want := b.emitBytesExpr(raw)
		if st.borrowed {
			b.stmt("assert_eq!((%s).as_slice(), %s, %q);", expr, want, ctx)
		} else {
			b.stmt("assert_eq!((%s).as_slice(), %s, %q);", expr, want, ctx)
		}
	case srvArray:
		vs := val.([]ir.Value)
		names := make([]string, st.arrayLen)
		av := b.fresh("ae")
		for i := 0; i < st.arrayLen; i++ {
			names[i] = fmt.Sprintf("%s_%d", av, i)
		}
		b.stmt("let [%s] = %s;", strings.Join(names, ", "), expr)
		for i, ev := range vs {
			eoff := -1
			if expectedOff >= 0 {
				eoff = expectedOff + i*st.elem.inlineSize
			}
			b.emitServerCheck(c, names[i], *st.elem, ev, fmt.Sprintf("%s[%d]", ctx, i), topLevelMsgVar, eoff, "")
		}
	case srvStruct, srvBox:
		if val == nil {
			b.stmt("assert!(%s.is_none(), %q);", expr, ctx+": expected None box")
			return
		}
		s := c.structsByFQ[st.declFQ]
		rec := val.(ir.Record)
		sv := b.fresh("st")
		if st.kind == srvBox {
			b.stmt("let Some(%s) = %s else { panic!(%q); };", sv, expr, ctx+": expected Some box")
		} else {
			b.stmt("let %s = %s;", sv, expr)
		}
		if len(s.Members) == 0 {
			return
		}
		fmap := recordFieldMap(rec)
		binds := make([]string, len(s.Members))
		bnames := make([]string, len(s.Members))
		for i, m := range s.Members {
			bnames[i] = b.fresh("sf")
			binds[i] = fmt.Sprintf("%s: %s", fieldIdent(string(m.Name)), bnames[i])
		}
		b.stmt("let %s::%s { %s } = %s;", bindingsCrate, st.rsName, strings.Join(binds, ", "), sv)
		for i, m := range s.Members {
			moff := -1
			if expectedOff >= 0 && st.kind == srvStruct {
				moff = expectedOff + m.FieldShapeV2.Offset
			}
			b.emitServerCheck(c, bnames[i], c.classifyServer(m.Type), fmap[string(m.Name)], ctx+"."+string(m.Name), topLevelMsgVar, moff, "")
		}
	case srvTable:
		tb := c.tablesByFQ[st.declFQ]
		rec := val.(ir.Record)
		fmap := recordFieldMap(rec)
		members := sortedTableMembers(tb)
		tv := b.fresh("tb")
		b.stmt("let %s = %s;", tv, expr)
		if len(members) == 0 {
			return
		}
		binds := make([]string, len(members))
		bnames := make([]string, len(members))
		for i, m := range members {
			bnames[i] = b.fresh("tf")
			binds[i] = fmt.Sprintf("%s: %s", fieldIdent(string(m.Name)), bnames[i])
		}
		b.stmt("let %s::%s { %s } = %s;", bindingsCrate, st.rsName, strings.Join(binds, ", "), tv)
		for i, m := range members {
			mv, present := fmap[string(m.Name)]
			if !present || mv == nil {
				b.stmt("assert!(%s.is_none(), %q);", bnames[i], ctx+"."+string(m.Name)+": expected None")
			} else {
				fv := b.fresh("tv")
				b.stmt("let Some(%s) = %s else { panic!(%q); };", fv, bnames[i], ctx+"."+string(m.Name)+": expected Some")
				b.emitServerCheck(c, fv, c.classifyServer(m.Type), mv, ctx+"."+string(m.Name), topLevelMsgVar, -1, "")
			}
		}
	case srvUnion:
		if val == nil {
			b.stmt("assert!(%s.is_none(), %q);", expr, ctx+": expected None union")
			return
		}
		u := c.unionsByFQ[st.declFQ]
		rec := val.(ir.Record)
		uv := b.fresh("un")
		if st.nullable {
			b.stmt("let Some(%s) = %s else { panic!(%q); };", uv, expr, ctx+": expected Some union")
		} else {
			b.stmt("let %s = %s;", uv, expr)
		}
		f := rec.Fields[0]
		if f.Key.IsUnknown() {
			ov := b.fresh("ord")
			b.stmt("let %s::%s::%s { ordinal: %s } = %s else { panic!(%q); };",
				bindingsCrate, st.rsName, unknownVariantName(u), ov, uv, ctx+": expected Unknown variant")
			b.stmt("assert_eq!(%s, %du64, %q);", ov, f.Key.UnknownOrdinal, ctx+": unknown ordinal mismatch")
			return
		}
		for _, m := range u.Members {
			if string(m.Name) == f.Key.Name {
				pv := b.fresh("up")
				b.stmt("let %s::%s::%s(%s) = %s else { panic!(%q); };",
					bindingsCrate, st.rsName, variantIdent(string(m.Name)), pv, uv, ctx+": unexpected union variant")
				b.emitServerCheck(c, pv, c.classifyServer(m.Type), f.Value, ctx+"."+f.Key.Name, topLevelMsgVar, -1, "")
				return
			}
		}
		b.stmt("panic!(%q);", ctx+": unknown union member "+f.Key.Name)
	}
}

// emitWireValueCheck validates `val` directly against FIDL v2 wire bytes inside `EncodedView`.
func (b *codeBuilder) emitWireValueCheck(c *schemaCtx, msgExpr, offExpr, oolVar string, t fidlgen.Type, val ir.Value, ctx string) {
	switch t.Kind {
	case fidlgen.PrimitiveType:
		switch t.PrimitiveSubtype {
		case fidlgen.Bool:
			b.stmt("assert_eq!(vx_fidl_codec::view::bool_at(%s, %s), Some(%t), %q);", msgExpr, offExpr, val.(bool), ctx)
		case fidlgen.Float32:
			var bits uint32
			if v, ok := val.(float64); ok {
				bits = math.Float32bits(float32(v))
			} else {
				bits = uint32(val.(ir.RawFloat))
			}
			b.stmt("assert_eq!(vx_fidl_codec::view::u32_at(%s, %s), Some(0x%08xu32), %q);", msgExpr, offExpr, bits, ctx)
		case fidlgen.Float64:
			var bits uint64
			if v, ok := val.(float64); ok {
				bits = math.Float64bits(v)
			} else {
				bits = uint64(val.(ir.RawFloat))
			}
			b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, %s), Some(0x%016xu64), %q);", msgExpr, offExpr, bits, ctx)
		default:
			want, _ := b.emitPrimExpr(t.PrimitiveSubtype, val)
			rs, _, _ := primRustName(t.PrimitiveSubtype)
			b.stmt("assert_eq!(vx_fidl_codec::view::%s_at(%s, %s), Some(%s), %q);", rs, msgExpr, offExpr, want, ctx)
		}
	case fidlgen.StringType:
		if val == nil {
			b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, %s), Some(0u64), %q);", msgExpr, offExpr, ctx)
			b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, (%s) + 8), Some(0u64), %q);", msgExpr, offExpr, ctx)
			return
		}
		sv := b.fresh("ws")
		b.stmt("let Some(%s) = vx_fidl_codec::view::take_str_present(%s, %s, &mut %s, usize::MAX) else { panic!(%q); };",
			sv, msgExpr, offExpr, oolVar, ctx+": wire str")
		b.stmt("assert_eq!(%s, %s, %q);", sv, b.emitStrExpr(val.(string)), ctx)
	case fidlgen.HandleType, fidlgen.EndpointType:
		if val == nil {
			b.stmt("assert_eq!(vx_fidl_codec::view::u32_at(%s, %s), Some(0u32), %q);", msgExpr, offExpr, ctx)
		} else {
			b.stmt("assert_eq!(vx_fidl_codec::view::u32_at(%s, %s), Some(u32::MAX), %q);", msgExpr, offExpr, ctx)
		}
	case fidlgen.ArrayType:
		vs := val.([]ir.Value)
		n := *t.ElementCount
		if t.ElementType.Kind == fidlgen.PrimitiveType && t.ElementType.PrimitiveSubtype == fidlgen.Uint8 {
			raw, _ := extractByteSlice(vs)
			b.stmt("assert_eq!(vx_fidl_codec::view::bytes_at(%s, %s, %dusize), Some(%s), %q);",
				msgExpr, offExpr, n, b.emitBytesExpr(raw), ctx)
			return
		}
		esz := t.ElementType.TypeShapeV2.InlineSize
		for i, ev := range vs {
			b.emitWireValueCheck(c, msgExpr, fmt.Sprintf("(%s) + %d", offExpr, i*esz), oolVar, *t.ElementType, ev, fmt.Sprintf("%s[%d]", ctx, i))
		}
	case fidlgen.VectorType:
		if val == nil {
			b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, %s), Some(0u64), %q);", msgExpr, offExpr, ctx)
			b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, (%s) + 8), Some(0u64), %q);", msgExpr, offExpr, ctx)
			return
		}
		vs := val.([]ir.Value)
		b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, %s), Some(%du64), %q);", msgExpr, offExpr, len(vs), ctx+": vec count")
		b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, (%s) + 8), Some(u64::MAX), %q);", msgExpr, offExpr, ctx+": vec present")
		if len(vs) == 0 {
			return
		}
		esz := t.ElementType.TypeShapeV2.InlineSize
		start := b.fresh("wvs")
		b.stmt("let %s = %s;", start, oolVar)
		b.stmt("%s += %dusize;", oolVar, al8(len(vs)*esz))
		if t.ElementType.Kind == fidlgen.PrimitiveType && t.ElementType.PrimitiveSubtype == fidlgen.Uint8 {
			raw, _ := extractByteSlice(vs)
			b.stmt("assert_eq!(vx_fidl_codec::view::bytes_at(%s, %s, %dusize), Some(%s), %q);",
				msgExpr, start, len(vs), b.emitBytesExpr(raw), ctx)
			return
		}
		for i, ev := range vs {
			b.emitWireValueCheck(c, msgExpr, fmt.Sprintf("(%s) + %d", start, i*esz), oolVar, *t.ElementType, ev, fmt.Sprintf("%s[%d]", ctx, i))
		}
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if e := c.enumsByFQ[fq]; e != nil {
			b.emitWireValueCheck(c, msgExpr, offExpr, oolVar, fidlgen.Type{Kind: fidlgen.PrimitiveType, PrimitiveSubtype: e.Type}, val, ctx)
			return
		}
		if bi := c.bitsByFQ[fq]; bi != nil {
			b.emitWireValueCheck(c, msgExpr, offExpr, oolVar, bi.Type, val, ctx)
			return
		}
		if c.protocolsByFQ[fq] != nil {
			if val == nil {
				b.stmt("assert_eq!(vx_fidl_codec::view::u32_at(%s, %s), Some(0u32), %q);", msgExpr, offExpr, ctx)
			} else {
				b.stmt("assert_eq!(vx_fidl_codec::view::u32_at(%s, %s), Some(u32::MAX), %q);", msgExpr, offExpr, ctx)
			}
			return
		}
		if s := c.structsByFQ[fq]; s != nil {
			if t.Nullable {
				if val == nil {
					b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, %s), Some(0u64), %q);", msgExpr, offExpr, ctx)
					return
				}
				b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, %s), Some(u64::MAX), %q);", msgExpr, offExpr, ctx)
				bs := b.fresh("wbs")
				b.stmt("let %s = %s;", bs, oolVar)
				b.stmt("%s += %dusize;", oolVar, al8(s.TypeShapeV2.InlineSize))
				offExpr = bs
			}
			if len(s.Members) == 0 {
				b.stmt("assert_eq!(vx_fidl_codec::view::u8_at(%s, %s), Some(0u8), %q);", msgExpr, offExpr, ctx)
				return
			}
			fmap := recordFieldMap(val.(ir.Record))
			for _, m := range s.Members {
				b.emitWireValueCheck(c, msgExpr, fmt.Sprintf("(%s) + %d", offExpr, m.FieldShapeV2.Offset), oolVar, m.Type, fmap[string(m.Name)], ctx+"."+string(m.Name))
			}
			return
		}
		if tb := c.tablesByFQ[fq]; tb != nil {
			maxOrd := b.fresh("wtm")
			b.stmt("let %s = vx_fidl_codec::view::u64_at(%s, %s).unwrap() as usize;", maxOrd, msgExpr, offExpr)
			b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, (%s) + 8), Some(u64::MAX), %q);", msgExpr, offExpr, ctx)
			envs := b.fresh("wte")
			b.stmt("let %s = %s;", envs, oolVar)
			b.stmt("%s += %s * 8;", oolVar, maxOrd)
			rec := val.(ir.Record)
			fmap := recordFieldMap(rec)
			memberByOrd := make(map[int]fidlgen.TableMember, len(tb.Members))
			highestKnown := 0
			for _, m := range tb.Members {
				memberByOrd[m.Ordinal] = m
				if m.Ordinal > highestKnown {
					highestKnown = m.Ordinal
				}
			}
			for ord := 1; ord <= highestKnown; ord++ {
				m, isKnown := memberByOrd[ord]
				mv, present := ir.Value(nil), false
				if isKnown {
					mv, present = fmap[string(m.Name)]
				}
				if present && mv != nil {
					b.stmt("assert!(%s >= %dusize, %q);", maxOrd, ord, ctx+"."+string(m.Name))
					ev := b.fresh("wtenv")
					eoff := fmt.Sprintf("(%s) + %d", envs, (ord-1)*8)
					b.stmt("let %s = vx_fidl_codec::view::table_envelope(%s, %s).unwrap();", ev, msgExpr, eoff)
					if m.Type.TypeShapeV2.InlineSize <= 4 {
						b.stmt("assert!(%s.is_inline(), %q);", ev, ctx+"."+string(m.Name))
						b.emitWireValueCheck(c, msgExpr, eoff, oolVar, m.Type, mv, ctx+"."+string(m.Name))
					} else {
						b.stmt("assert!(%s.is_out_of_line(), %q);", ev, ctx+"."+string(m.Name))
						vo := b.fresh("wtvo")
						b.stmt("let %s = %s;", vo, oolVar)
						b.stmt("%s += %dusize;", oolVar, al8(m.Type.TypeShapeV2.InlineSize))
						b.emitWireValueCheck(c, msgExpr, vo, oolVar, m.Type, mv, ctx+"."+string(m.Name))
					}
				} else {
					b.stmt("if %s >= %dusize { let _e = vx_fidl_codec::view::table_envelope(%s, (%s) + %d).unwrap(); assert!(%t || _e.is_zero(), %q); if _e.is_out_of_line() { %s += _e.bytes_or_inline as usize; } }",
						maxOrd, ord, msgExpr, envs, (ord-1)*8, !isKnown, ctx+": unexpected table field", oolVar)
				}
			}
			b.stmt("for _ord in %dusize..=%s { let _e = vx_fidl_codec::view::table_envelope(%s, (%s) + (_ord - 1) * 8).unwrap(); if _e.is_out_of_line() { %s += _e.bytes_or_inline as usize; } }",
				highestKnown+1, maxOrd, msgExpr, envs, oolVar)
			return
		}
		if u := c.unionsByFQ[fq]; u != nil {
			if val == nil {
				b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, %s), Some(0u64), %q);", msgExpr, offExpr, ctx)
				return
			}
			rec := val.(ir.Record)
			f := rec.Fields[0]
			ev := b.fresh("wuenv")
			eoff := fmt.Sprintf("(%s) + 8", offExpr)
			b.stmt("let %s = vx_fidl_codec::view::table_envelope(%s, %s).unwrap();", ev, msgExpr, eoff)
			if f.Key.IsUnknown() {
				b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, %s), Some(%du64), %q);", msgExpr, offExpr, f.Key.UnknownOrdinal, ctx)
				b.stmt("assert!(!%s.is_zero(), %q);", ev, ctx)
				b.stmt("if %s.is_out_of_line() { %s += %s.bytes_or_inline as usize; }", ev, oolVar, ev)
				return
			}
			for _, m := range u.Members {
				if string(m.Name) == f.Key.Name {
					b.stmt("assert_eq!(vx_fidl_codec::view::u64_at(%s, %s), Some(%du64), %q);", msgExpr, offExpr, m.Ordinal, ctx)
					if m.Type.TypeShapeV2.InlineSize <= 4 {
						b.stmt("assert!(%s.is_inline(), %q);", ev, ctx)
						b.emitWireValueCheck(c, msgExpr, eoff, oolVar, m.Type, f.Value, ctx+"."+f.Key.Name)
					} else {
						b.stmt("assert!(%s.is_out_of_line(), %q);", ev, ctx)
						vo := b.fresh("wuvo")
						b.stmt("let %s = %s;", vo, oolVar)
						b.stmt("%s += %dusize;", oolVar, al8(m.Type.TypeShapeV2.InlineSize))
						b.emitWireValueCheck(c, msgExpr, vo, oolVar, m.Type, f.Value, ctx+"."+f.Key.Name)
					}
					return
				}
			}
		}
	}
}

// emitAsyncFieldCheck checks a decoded field from `ConformanceAsyncProxy::decode_on_*_event`.
func (b *codeBuilder) emitAsyncFieldCheck(c *schemaCtx, expr string, fp asyncFieldPlan, val ir.Value, ctx string) {
	if fp.ty.kind == asyncPrim && fp.ty.primSub == fidlgen.Int32 && fp.fidlName == "status" {
		want, _ := b.emitPrimExpr(fidlgen.Int32, val)
		sv := b.fresh("st_res")
		b.stmt("let %s: Result<(), vx_zx::Status> = %s;", sv, expr)
		b.stmt("match %s { Ok(()) => assert_eq!(0i32, %s, %q), Err(e) => assert_eq!(e.into_raw(), %s, %q) }", sv, want, ctx, want, ctx)
		return
	}
	b.emitServerCheck(c, expr, c.classifyServer(fp.irType), val, ctx, "", -1, "")
}

// emitPersistCheck checks a decoded `persist::unpersist_*` value (`<Name>View`).
func (b *codeBuilder) emitPersistCheck(c *schemaCtx, expr string, t fidlgen.Type, val ir.Value, ctx string) {
	switch t.Kind {
	case fidlgen.PrimitiveType:
		b.emitPrimCheck(expr, t.PrimitiveSubtype, val, ctx)
	case fidlgen.StringType:
		b.emitStrCheck(expr, t.Nullable, val, ctx)
	case fidlgen.VectorType:
		el := *t.ElementType
		if el.Kind == fidlgen.PrimitiveType && el.PrimitiveSubtype == fidlgen.Uint8 {
			b.emitBytesCheck(expr, t.Nullable, val, ctx)
			return
		}
		if val == nil {
			b.stmt("assert!(%s.is_none(), %q);", expr, ctx+": expected None vec")
			return
		}
		vs := val.([]ir.Value)
		vv := b.fresh("pvv")
		if t.Nullable {
			b.stmt("let Some(mut %s) = %s else { panic!(%q); };", vv, expr, ctx+": expected Some vec")
		} else {
			b.stmt("let mut %s = %s;", vv, expr)
		}
		b.stmt("assert_eq!(%s.len(), %dusize, %q);", vv, len(vs), ctx+": vec len")
		for i, ev := range vs {
			elem := b.fresh("pel")
			b.stmt("let Some(%s) = %s.next() else { panic!(%q); };", elem, vv, fmt.Sprintf("%s[%d]", ctx, i))
			b.emitPersistCheck(c, elem, el, ev, fmt.Sprintf("%s[%d]", ctx, i))
		}
		b.stmt("assert!(%s.next().is_none(), %q);", vv, ctx+": trailing vec elem")
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if e := c.enumsByFQ[fq]; e != nil {
			b.emitEnumCheck(persistCrate, expr, e, val, ctx)
			return
		}
		if bi := c.bitsByFQ[fq]; bi != nil {
			b.emitBitsCheck(expr, bi, val, ctx)
			return
		}
		viewName := typeIdent(fq) + "View"
		if s := c.structsByFQ[fq]; s != nil {
			if val == nil {
				b.stmt("assert!(%s.is_none(), %q);", expr, ctx+": expected None box")
				return
			}
			sv := b.fresh("pst")
			if t.Nullable {
				b.stmt("let Some(%s) = %s else { panic!(%q); };", sv, expr, ctx+": expected Some box")
			} else {
				b.stmt("let %s = %s;", sv, expr)
			}
			if len(s.Members) == 0 {
				return
			}
			fmap := recordFieldMap(val.(ir.Record))
			for _, m := range s.Members {
				b.emitPersistCheck(c, sv+"."+fieldIdent(string(m.Name)), m.Type, fmap[string(m.Name)], ctx+"."+string(m.Name))
			}
			return
		}
		if tb := c.tablesByFQ[fq]; tb != nil {
			tv := b.fresh("ptb")
			b.stmt("let %s = %s;", tv, expr)
			fmap := recordFieldMap(val.(ir.Record))
			for _, m := range sortedTableMembers(tb) {
				mv, present := fmap[string(m.Name)]
				fexpr := tv + "." + fieldIdent(string(m.Name))
				if !present || mv == nil {
					b.stmt("assert!(%s.is_none(), %q);", fexpr, ctx+"."+string(m.Name))
				} else {
					fv := b.fresh("ptv")
					b.stmt("let Some(%s) = %s else { panic!(%q); };", fv, fexpr, ctx+"."+string(m.Name))
					b.emitPersistCheck(c, fv, m.Type, mv, ctx+"."+string(m.Name))
				}
			}
			return
		}
		if u := c.unionsByFQ[fq]; u != nil {
			if val == nil {
				b.stmt("assert!(%s.is_none(), %q);", expr, ctx+": expected None union")
				return
			}
			uv := b.fresh("pun")
			if t.Nullable {
				b.stmt("let Some(%s) = %s else { panic!(%q); };", uv, expr, ctx+": expected Some union")
			} else {
				b.stmt("let %s = %s;", uv, expr)
			}
			f := val.(ir.Record).Fields[0]
			if f.Key.IsUnknown() {
				ov := b.fresh("pord")
				b.stmt("let %s::%s::%s { ordinal: %s } = %s else { panic!(%q); };",
					persistCrate, viewName, unknownVariantName(u), ov, uv, ctx+": expected Unknown")
				b.stmt("assert_eq!(%s, %du64, %q);", ov, f.Key.UnknownOrdinal, ctx)
				return
			}
			for _, m := range u.Members {
				if string(m.Name) == f.Key.Name {
					pv := b.fresh("pup")
					b.stmt("let %s::%s::%s(%s) = %s else { panic!(%q); };",
						persistCrate, viewName, variantIdent(string(m.Name)), pv, uv, ctx+": wrong variant")
					b.emitPersistCheck(c, pv, m.Type, f.Value, ctx+"."+f.Key.Name)
					return
				}
			}
		}
	}
}

// collectDecodedHandleInfo traverses `(t, val)` in decode order to find:
//   - `usedKnown`: handle indices consumed by known (typed or EncodedView) fields
//   - `opaque`: handle indices residing inside `EncodedView` fields (not yet extracted)
//   - `attenuations`: `(handleIdx, targetRights)` where `take_handle_info_checked`
//     calls `zx_handle_replace`.
type decodeHandlePlan struct {
	usedKnown    map[int]bool
	opaque       map[int]bool
	attenuations [][2]uint32
}

func collectHandles(c *schemaCtx, t fidlgen.Type, val ir.Value, inOpaque bool, handleDefs []ir.HandleDef, out *decodeHandlePlan) {
	if val == nil {
		return
	}
	if dr, ok := val.(ir.DecodedRecord); ok {
		for _, h := range dr.Encoding.Handles {
			out.usedKnown[int(h)] = true
			if inOpaque {
				out.opaque[int(h)] = true
			}
		}
		return
	}
	st := c.classifyServer(t)
	nowOpaque := inOpaque || st.kind == srvRaw
	if _, _, obj, rights, isH := c.classifyHandleElem(t); isH {
		_ = obj
		var idx int
		switch v := val.(type) {
		case ir.Handle:
			idx = int(v)
		case ir.RestrictedHandle:
			idx = int(v.Handle)
		default:
			return
		}
		out.usedKnown[idx] = true
		if nowOpaque {
			out.opaque[idx] = true
			return
		}
		hd := handleDefs[idx]
		actualObj := uint32(fidlgen.ObjectTypeFromHandleSubtype(hd.Subtype))
		actualRights := resolveDefaultRights(actualObj, uint32(hd.Rights))
		if rights != zxRightSameRights && actualRights != zxRightSameRights && actualRights != rights && (actualRights&rights) == rights {
			out.attenuations = append(out.attenuations, [2]uint32{uint32(idx), rights})
		}
		return
	}
	switch t.Kind {
	case fidlgen.ArrayType, fidlgen.VectorType:
		for _, ev := range val.([]ir.Value) {
			collectHandles(c, *t.ElementType, ev, nowOpaque, handleDefs, out)
		}
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if s := c.structsByFQ[fq]; s != nil {
			fmap := recordFieldMap(val.(ir.Record))
			for _, m := range s.Members {
				collectHandles(c, m.Type, fmap[string(m.Name)], nowOpaque, handleDefs, out)
			}
		} else if tb := c.tablesByFQ[fq]; tb != nil {
			fmap := recordFieldMap(val.(ir.Record))
			for _, m := range sortedTableMembers(tb) {
				if mv, ok := fmap[string(m.Name)]; ok {
					collectHandles(c, m.Type, mv, nowOpaque, handleDefs, out)
				}
			}
		} else if u := c.unionsByFQ[fq]; u != nil {
			rec := val.(ir.Record)
			if len(rec.Fields) == 1 && rec.Fields[0].Key.IsKnown() {
				for _, m := range u.Members {
					if string(m.Name) == rec.Fields[0].Key.Name {
						collectHandles(c, m.Type, rec.Fields[0].Value, nowOpaque, handleDefs, out)
						break
					}
				}
			}
		}
	}
}

type schemaDisp struct {
	idx    int
	obj    uint32
	rights uint32
}

// collectSchemaDispositions collects `(handleIdx, schemaObjType, schemaRights)`
// in FIDL v2 DFS wire traversal order for `success` tests (`CheckHandleRights == false`).
func collectSchemaDispositions(c *schemaCtx, t fidlgen.Type, val ir.Value, out *[]schemaDisp) {
	if val == nil {
		return
	}
	if _, _, obj, rights, isH := c.classifyHandleElem(t); isH {
		var idx int
		switch v := val.(type) {
		case ir.Handle:
			idx = int(v)
		case ir.RestrictedHandle:
			idx = int(v.Handle)
		default:
			return
		}
		*out = append(*out, schemaDisp{idx: idx, obj: obj, rights: rights})
		return
	}
	switch t.Kind {
	case fidlgen.ArrayType, fidlgen.VectorType:
		for _, ev := range val.([]ir.Value) {
			collectSchemaDispositions(c, *t.ElementType, ev, out)
		}
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if s := c.structsByFQ[fq]; s != nil {
			fmap := recordFieldMap(val.(ir.Record))
			for _, m := range s.Members {
				collectSchemaDispositions(c, m.Type, fmap[string(m.Name)], out)
			}
		} else if tb := c.tablesByFQ[fq]; tb != nil {
			fmap := recordFieldMap(val.(ir.Record))
			for _, m := range sortedTableMembers(tb) {
				if mv, ok := fmap[string(m.Name)]; ok {
					collectSchemaDispositions(c, m.Type, mv, out)
				}
			}
		} else if u := c.unionsByFQ[fq]; u != nil {
			rec := val.(ir.Record)
			if len(rec.Fields) == 1 && rec.Fields[0].Key.IsKnown() {
				for _, m := range u.Members {
					if string(m.Name) == rec.Fields[0].Key.Name {
						collectSchemaDispositions(c, m.Type, rec.Fields[0].Value, out)
						break
					}
				}
			}
		}
	}
}

// wireOolEnd returns the exact OOL cursor offset after skipping `f` in `msg`
// starting at `ool` (used so deep `EncodedView` checks on a field start at the
// right OOL offset when a preceding field also had OOL bytes).
func advanceWireOol(c *schemaCtx, msg []byte, off, ool int, t fidlgen.Type) (int, bool) {
	if off < 0 || off+t.TypeShapeV2.InlineSize > len(msg) {
		return 0, false
	}
	switch t.Kind {
	case fidlgen.PrimitiveType, fidlgen.HandleType, fidlgen.EndpointType, fidlgen.InternalType:
		return ool, true
	case fidlgen.StringType:
		if off+16 > len(msg) {
			return 0, false
		}
		cnt := int(binary.LittleEndian.Uint64(msg[off : off+8]))
		pres := binary.LittleEndian.Uint64(msg[off+8 : off+16])
		if pres == 0 {
			return ool, true
		}
		return ool + al8(cnt), true
	case fidlgen.ArrayType:
		n := *t.ElementCount
		esz := t.ElementType.TypeShapeV2.InlineSize
		for i := 0; i < n; i++ {
			var ok bool
			ool, ok = advanceWireOol(c, msg, off+i*esz, ool, *t.ElementType)
			if !ok {
				return 0, false
			}
		}
		return ool, true
	case fidlgen.VectorType:
		if off+16 > len(msg) {
			return 0, false
		}
		cnt := int(binary.LittleEndian.Uint64(msg[off : off+8]))
		pres := binary.LittleEndian.Uint64(msg[off+8 : off+16])
		if pres == 0 || cnt == 0 {
			return ool, true
		}
		esz := t.ElementType.TypeShapeV2.InlineSize
		start := ool
		ool += al8(cnt * esz)
		for i := 0; i < cnt; i++ {
			var ok bool
			ool, ok = advanceWireOol(c, msg, start+i*esz, ool, *t.ElementType)
			if !ok {
				return 0, false
			}
		}
		return ool, true
	case fidlgen.IdentifierType:
		fq := string(t.Identifier)
		if c.enumsByFQ[fq] != nil || c.bitsByFQ[fq] != nil || c.protocolsByFQ[fq] != nil {
			return ool, true
		}
		if s := c.structsByFQ[fq]; s != nil {
			if t.Nullable {
				if off+8 > len(msg) {
					return 0, false
				}
				if binary.LittleEndian.Uint64(msg[off:off+8]) == 0 {
					return ool, true
				}
				start := ool
				ool += al8(s.TypeShapeV2.InlineSize)
				off = start
			}
			for _, m := range s.Members {
				var ok bool
				ool, ok = advanceWireOol(c, msg, off+m.FieldShapeV2.Offset, ool, m.Type)
				if !ok {
					return 0, false
				}
			}
			return ool, true
		}
		if c.tablesByFQ[fq] != nil {
			if off+16 > len(msg) {
				return 0, false
			}
			cnt := int(binary.LittleEndian.Uint64(msg[off : off+8]))
			envs := ool
			ool += cnt * 8
			for i := 0; i < cnt; i++ {
				eo := envs + i*8
				if eo+8 > len(msg) {
					return 0, false
				}
				flags := binary.LittleEndian.Uint16(msg[eo+6 : eo+8])
				numBytes := int(binary.LittleEndian.Uint32(msg[eo : eo+4]))
				if flags == 0 && numBytes > 0 {
					ool += numBytes
				}
			}
			return ool, true
		}
		if c.unionsByFQ[fq] != nil {
			if off+16 > len(msg) {
				return 0, false
			}
			ord := binary.LittleEndian.Uint64(msg[off : off+8])
			if ord == 0 {
				return ool, true
			}
			flags := binary.LittleEndian.Uint16(msg[off+14 : off+16])
			numBytes := int(binary.LittleEndian.Uint32(msg[off+8 : off+12]))
			if flags == 0 && numBytes > 0 {
				ool += numBytes
			}
			return ool, true
		}
	}
	return 0, false
}
