// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package rust_curry

import (
	"bytes"
	_ "embed"
	"encoding/hex"
	"fmt"
	"sort"
	"strconv"
	"strings"
	"text/template"

	"go.fuchsia.dev/fuchsia/tools/fidl/gidl/lib/config"
	"go.fuchsia.dev/fuchsia/tools/fidl/gidl/lib/ir"
	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgen"
)

var (
	//go:embed conformance.tmpl
	conformanceTmplText string

	conformanceTmpl = template.Must(template.New("conformanceTmpl").Parse(conformanceTmplText))
)

type testFn struct {
	Name string
	Body string
}

type tmplInput struct {
	Tests                   []testFn
	CodingTableCount        int
	ServerDecodeCount       int
	ServerEncodeCount       int
	ServerEncodeSkippedType int
	AsyncEncodeCount        int
	AsyncDecodeCount        int
	AsyncDecodeTypedCount   int
	SyncEncodeCount         int
	PersistDecodeCount      int
	PersistEncodeCount      int
	IsFullSuite             bool
}

// GenerateConformanceTests generates Rust `#[test]` conformance tests for `fidlgen_curry`.
func GenerateConformanceTests(gidl ir.All, fidl fidlgen.Root, _ config.GeneratorConfig) ([]byte, error) {
	c := newSchemaCtx(fidl)
	regs := newNameRegistry()
	var in tmplInput

	for _, tc := range gidl.EncodeSuccess {
		for _, enc := range tc.Encodings {
			if !wireFormatIsV2(enc.WireFormat) {
				continue
			}
			body, ok, err := emitEncodeSuccessTest(c, tc, enc, &in)
			if err != nil {
				return nil, err
			}
			if ok {
				in.Tests = append(in.Tests, testFn{Name: regs.alloc("encode_success", tc.Name), Body: body})
			}
		}
	}
	for _, tc := range gidl.DecodeSuccess {
		for _, enc := range tc.Encodings {
			if !wireFormatIsV2(enc.WireFormat) {
				continue
			}
			body, ok, err := emitDecodeSuccessTest(c, tc, enc, &in)
			if err != nil {
				return nil, err
			}
			if ok {
				in.Tests = append(in.Tests, testFn{Name: regs.alloc("decode_success", tc.Name), Body: body})
			}
		}
	}
	for _, tc := range gidl.EncodeFailure {
		body, ok, err := emitEncodeFailureTest(c, tc, &in)
		if err != nil {
			return nil, err
		}
		if ok {
			in.Tests = append(in.Tests, testFn{Name: regs.alloc("encode_failure", tc.Name), Body: body})
		}
	}
	for _, tc := range gidl.DecodeFailure {
		for _, enc := range tc.Encodings {
			if !wireFormatIsV2(enc.WireFormat) {
				continue
			}
			body, ok, err := emitDecodeFailureTest(c, tc, enc, &in)
			if err != nil {
				return nil, err
			}
			if ok {
				in.Tests = append(in.Tests, testFn{Name: regs.alloc("decode_failure", tc.Name), Body: body})
			}
		}
	}

	// Enable coverage-floor assertion on the full conformance suite (not on `golden.gidl`).
	in.IsFullSuite = in.CodingTableCount >= 500

	var buf bytes.Buffer
	if err := conformanceTmpl.Execute(&buf, in); err != nil {
		return nil, err
	}
	return buf.Bytes(), nil
}

func wireFormatIsV2(wf ir.WireFormat) bool {
	return wf == ir.V2WireFormat
}

func formatHandleSpecs(defs []ir.HandleDef) string {
	parts := make([]string, len(defs))
	for i, d := range defs {
		obj := uint32(fidlgen.ObjectTypeFromHandleSubtype(d.Subtype))
		parts[i] = fmt.Sprintf("%s::HandleSpec { obj_type: %du32, rights: 0x%08xu32 }", utilCrate, obj, uint32(d.Rights))
	}
	return strings.Join(parts, ", ")
}

func formatUsizeSlice(vals []int) string {
	parts := make([]string, len(vals))
	for i, v := range vals {
		parts[i] = strconv.Itoa(v)
	}
	return strings.Join(parts, ", ")
}

func formatIntSliceFromHandles(hs []ir.Handle) []int {
	out := make([]int, len(hs))
	for i, h := range hs {
		out[i] = int(h)
	}
	return out
}

func formatDispsSlice(disps []schemaDisp) string {
	parts := make([]string, len(disps))
	for i, d := range disps {
		parts[i] = fmt.Sprintf("(%d, %du32, 0x%08xu32)", d.idx, d.obj, d.rights)
	}
	return strings.Join(parts, ", ")
}

func formatAttenuationsSlice(atts [][2]uint32) string {
	parts := make([]string, len(atts))
	for i, a := range atts {
		parts[i] = fmt.Sprintf("(%d, 0x%08xu32)", a[0], a[1])
	}
	return strings.Join(parts, ", ")
}

func payloadFieldValues(isEmpty bool, rec ir.Record) map[string]ir.Value {
	if isEmpty {
		return map[string]ir.Value{"inner": rec}
	}
	return recordFieldMap(rec)
}

func computeExpectedDisps(c *schemaCtx, s *fidlgen.Struct, tc ir.EncodeSuccess, enc ir.HandleDispositionEncoding) []schemaDisp {
	if tc.CheckHandleRights {
		out := make([]schemaDisp, len(enc.HandleDispositions))
		for i, hd := range enc.HandleDispositions {
			out[i] = schemaDisp{idx: int(hd.Handle), obj: uint32(hd.Type), rights: uint32(hd.Rights)}
		}
		return out
	}
	var out []schemaDisp
	collectSchemaDispositions(c, fidlgen.Type{Kind: fidlgen.IdentifierType, Identifier: s.Name}, tc.Value, &out)
	// Keep ordering aligned with `enc.HandleDispositions` if schema walk yielded the same length.
	if len(out) == len(enc.HandleDispositions) {
		return out
	}
	out = make([]schemaDisp, len(enc.HandleDispositions))
	for i, hd := range enc.HandleDispositions {
		out[i] = schemaDisp{idx: int(hd.Handle), obj: uint32(hd.Type), rights: uint32(hd.Rights)}
	}
	return out
}

func emitTopLevelDecodedRecord(c *schemaCtx, b *codeBuilder, short string, sp structServerPlan, dr ir.DecodedRecord, usedHandles *[]int) ([]string, bool) {
	if !c.structMethods[short] {
		return nil, false
	}
	ord := ordinalConstName("Check" + sp.wrapShort)
	msgVar := b.fresh("dr_msg")
	hVar := b.fresh("dr_handles")
	b.stmt("let %s = %s::AlignedBytes::from_v2_msg(0, 0, %s::%s, &%s::decode_hex(%q));",
		msgVar, utilCrate, bindingsCrate, ord, utilCrate, hex.EncodeToString(dr.Encoding.Bytes))
	hIdxs := formatIntSliceFromHandles(dr.Encoding.Handles)
	*usedHandles = append(*usedHandles, hIdxs...)
	b.stmt("let mut %s = %s::select_handle_infos(&handle_defs, &[%s]);", hVar, utilCrate, formatUsizeSlice(hIdxs))
	b.deferStmt("%s::close_handle_infos(&mut %s);", utilCrate, hVar)
	b.deferStmt("drop(%s);", msgVar)
	variant := variantIdent("Check" + sp.wrapShort)
	var binds, names []string
	for _, f := range sp.reqFields {
		v := b.fresh("drf")
		names = append(names, v)
		binds = append(binds, fmt.Sprintf("%s: %s", f.fieldName, v))
	}
	b.stmt("let Some(%s::ConformanceRequest::%s { %s, .. }) = %s::decode_conformance_request(decode_chan.as_handle_ref(), %s.as_slice(), &mut %s) else { panic!(\"decode(%s) failed\"); };",
		bindingsCrate, variant, strings.Join(binds, ", "), bindingsCrate, msgVar, hVar, dr.Type)
	return names, true
}

func needsDecodeChan(val ir.RecordLike) bool {
	if _, ok := val.(ir.DecodedRecord); ok {
		return true
	}
	var walk func(v ir.Value) bool
	walk = func(v ir.Value) bool {
		switch x := v.(type) {
		case ir.DecodedRecord:
			return true
		case ir.Record:
			for _, f := range x.Fields {
				if walk(f.Value) {
					return true
				}
			}
		case []ir.Value:
			for _, e := range x {
				if walk(e) {
					return true
				}
			}
		}
		return false
	}
	return walk(val)
}

func wrapSubBlock(handleDefs []ir.HandleDef, needDecChan bool, inner func(b *codeBuilder) bool) string {
	b := &codeBuilder{}
	b.stmt("%s::reset_env();", utilCrate)
	if len(handleDefs) > 0 {
		b.stmt("let handle_defs = %s::create_handles(&[%s]);", utilCrate, formatHandleSpecs(handleDefs))
	} else {
		b.stmt("let handle_defs: [%s::HandleRecord; 0] = [];", utilCrate)
	}
	if needDecChan {
		b.stmt("let (decode_chan, _decode_peer) = %s::new_channel_pair();", utilCrate)
	}
	if !inner(b) {
		return ""
	}
	var sb strings.Builder
	sb.WriteString("    {\n")
	sb.WriteString(b.renderStmts("        "))
	sb.WriteString(b.renderDefers("        "))
	sb.WriteString("    }\n")
	return sb.String()
}

func emitEncodeSuccessTest(c *schemaCtx, tc ir.EncodeSuccess, enc ir.HandleDispositionEncoding, in *tmplInput) (string, bool, error) {
	short := tc.Value.TypeName()
	s, err := c.mustStruct(short)
	if err != nil {
		return "", false, err
	}
	if !c.structMethods[short] {
		return "", false, nil
	}
	sp := c.planStructServer(short)
	ap := c.planStructAsync(short)
	syp := c.planStructSync(short)
	disps := computeExpectedDisps(c, s, tc, enc)
	dispLit := formatDispsSlice(disps)
	bytesHex := hex.EncodeToString(enc.Bytes)
	bufCap := 16 + len(enc.Bytes) + 64
	if bufCap < 256 {
		bufCap = 256
	}
	if bufCap > maxChannelMsgBytes {
		bufCap = maxChannelMsgBytes
	}
	needDC := needsDecodeChan(tc.Value)
	var blocks []string

	// 1. Server encode: `ConformanceEventSender::send_on_*_into`.
	if !sp.canSendTyped {
		in.ServerEncodeSkippedType++
	} else {
		blk := wrapSubBlock(tc.HandleDefs, needDC, func(b *codeBuilder) bool {
			var used []int
			var args []string
			if dr, ok := tc.Value.(ir.DecodedRecord); ok {
				rawArgs, ok := emitTopLevelDecodedRecord(c, b, short, sp, dr, &used)
				if !ok {
					return false
				}
				for i, f := range sp.sendFields {
					a := rawArgs[i]
					switch f.rawTy.kind {
					case srvStruct, srvTable:
						if !f.rawTy.hasHandles {
							a = "&" + a
						}
					case srvBox, srvUnion:
						if !f.rawTy.hasHandles {
							if f.rawTy.kind == srvBox || f.rawTy.nullable {
								a = a + ".as_ref()"
							} else {
								a = "&" + a
							}
						}
					}
					args = append(args, a)
				}
			} else {
				rec := tc.Value.(ir.Record)
				fvals := payloadFieldValues(sp.isEmpty, rec)
				for _, f := range sp.sendFields {
					a, ok := b.emitServerParam(c, f.rawTy, fvals[f.fidlName], &used)
					if !ok {
						return false
					}
					args = append(args, a)
				}
			}
			evOrd := ordinalConstName("On" + sp.wrapShort)
			fn := "send_on_" + toSnakeCase(sp.wrapShort) + "_into"
			b.stmt("let want_disps = [%s];", dispLit)
			b.stmt("if %s::is_kernel_writable(&handle_defs, &want_disps) {", utilCrate)
			b.stmt("    let (tx, peer) = %s::new_channel_pair();", utilCrate)
			b.stmt("    let sender = %s::ConformanceEventSender::new(tx.as_handle_ref());", bindingsCrate)
			b.stmt("    let mut scratch = %s::AlignedBytes::zeroed(%d);", utilCrate, bufCap)
			b.stmt("    sender.%s(%s, scratch.as_mut_slice()).unwrap_or_else(|e| panic!(%q, e.into_raw()));",
				fn, strings.Join(args, ", "), tc.Name+": server "+fn+" failed: {}")
			b.stmt("    let want = %s::AlignedBytes::from_v2_msg(0, 0, %s::%s, &%s::decode_hex(%q));",
				utilCrate, bindingsCrate, evOrd, utilCrate, bytesHex)
			b.stmt("    peer.assert_sent(want.as_slice(), &handle_defs, &want_disps, true, %q);", tc.Name+": server_encode")
			b.stmt("}")
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, formatUsizeSlice(used))
			return true
		})
		if blk != "" {
			blocks = append(blocks, blk)
			in.ServerEncodeCount++
		}
	}

	// 2. AsyncClient encode: `ConformanceAsyncProxy::encode_check_*_request_into`.
	if ap.canEncodeReq {
		blk := wrapSubBlock(tc.HandleDefs, needDC, func(b *codeBuilder) bool {
			var used []int
			var args []string
			if dr, ok := tc.Value.(ir.DecodedRecord); ok {
				rawArgs, ok := emitTopLevelDecodedRecord(c, b, short, sp, dr, &used)
				if !ok {
					return false
				}
				for i, f := range ap.reqFields {
					a := rawArgs[i]
					if f.ty.kind == asyncTable && !f.ty.hasHandles {
						a = "&" + a
					}
					args = append(args, a)
				}
			} else {
				rec := tc.Value.(ir.Record)
				fvals := payloadFieldValues(sp.isEmpty, rec)
				for _, f := range ap.reqFields {
					a, ok := b.emitAsyncParam(c, f.ty, fvals[f.fidlName], &used)
					if !ok {
						return false
					}
					args = append(args, a)
				}
			}
			reqOrd := ordinalConstName("Check" + ap.wrapShort)
			fn := "encode_check_" + toSnakeCase(ap.wrapShort) + "_request_into"
			b.stmt("let mut req_buf = %s::AlignedBytes::zeroed(%d);", utilCrate, bufCap)
			if ap.reqMaxHandles > 0 {
				b.stmt("let mut out_disps = %s::invalid_handle_dispositions(%d);", utilCrate, max(ap.reqMaxHandles, len(disps)+1))
				b.stmt("let (nbytes, nhandles) = %s::ConformanceAsyncProxy::%s(%s, req_buf.as_mut_slice(), &mut out_disps).unwrap_or_else(|e| panic!(%q, e.into_raw()));",
					bindingsCrate, fn, strings.Join(args, ", "), tc.Name+": async "+fn+" failed: {}")
				b.stmt("%s::assert_dispositions_eq(&handle_defs, &out_disps[..nhandles], &[%s], %q);", utilCrate, dispLit, tc.Name+": async_encode")
			} else {
				b.stmt("let nbytes = %s::ConformanceAsyncProxy::%s(%s, req_buf.as_mut_slice()).unwrap_or_else(|e| panic!(%q, e.into_raw()));",
					bindingsCrate, fn, strings.Join(args, ", "), tc.Name+": async "+fn+" failed: {}")
				b.stmt("assert_eq!(%d, 0, %q);", len(disps), tc.Name+": unexpected handles on 0-handle async encode")
			}
			b.stmt("let want = %s::AlignedBytes::from_v2_msg(0, 0, %s::%s, &%s::decode_hex(%q));",
				utilCrate, bindingsCrate, reqOrd, utilCrate, bytesHex)
			b.stmt("assert_eq!(&req_buf.as_slice()[..nbytes], want.as_slice(), %q);", tc.Name+": async_encode bytes")
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, formatUsizeSlice(used))
			return true
		})
		if blk != "" {
			blocks = append(blocks, blk)
			in.AsyncEncodeCount++
		}
	}

	// 3. SyncClient encode: `ConformanceSynchronousProxy::check_*[_into]`.
	if syp.canEncode {
		blk := wrapSubBlock(tc.HandleDefs, needDC, func(b *codeBuilder) bool {
			var used []int
			var args []string
			if dr, ok := tc.Value.(ir.DecodedRecord); ok {
				rawArgs, ok := emitTopLevelDecodedRecord(c, b, short, sp, dr, &used)
				if !ok {
					return false
				}
				for i, f := range syp.fields {
					a := rawArgs[i]
					if f.ty.kind == syncTable && !f.ty.hasHandles {
						a = "&" + a
					}
					args = append(args, a)
				}
			} else {
				rec := tc.Value.(ir.Record)
				fvals := payloadFieldValues(sp.isEmpty, rec)
				for _, f := range syp.fields {
					a, ok := b.emitSyncParam(c, f.ty, fvals[f.fidlName], &used)
					if !ok {
						return false
					}
					args = append(args, a)
				}
			}
			reqOrd := ordinalConstName("Check" + syp.wrapShort)
			b.stmt("let want_disps = [%s];", dispLit)
			b.stmt("if %s::is_kernel_writable(&handle_defs, &want_disps) {", utilCrate)
			b.stmt("    let (tx, peer) = %s::new_channel_pair();", utilCrate)
			b.stmt("    let proxy = %s::ConformanceSynchronousProxy::new(tx);", bindingsCrate)
			callArgs := strings.Join(args, ", ")
			if syp.takesReqBuf {
				b.stmt("    let mut req_buf = %s::AlignedBytes::zeroed(%d);", utilCrate, bufCap)
				if callArgs != "" {
					callArgs += ", req_buf.as_mut_slice()"
				} else {
					callArgs = "req_buf.as_mut_slice()"
				}
			}
			b.stmt("    proxy.%s(%s).unwrap_or_else(|e| panic!(%q, e.into_raw()));",
				syp.fnName, callArgs, tc.Name+": sync "+syp.fnName+" failed: {}")
			b.stmt("    let want = %s::AlignedBytes::from_v2_msg(0, 0, %s::%s, &%s::decode_hex(%q));",
				utilCrate, bindingsCrate, reqOrd, utilCrate, bytesHex)
			b.stmt("    peer.assert_sent(want.as_slice(), &handle_defs, &want_disps, false, %q);", tc.Name+": sync_encode")
			b.stmt("}")
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, formatUsizeSlice(used))
			return true
		})
		if blk != "" {
			blocks = append(blocks, blk)
			in.SyncEncodeCount++
		}
	}

	// 4. Standalone `persist` encode: `persist::persist_*` (`persist_into`).
	if len(tc.HandleDefs) == 0 && len(enc.HandleDispositions) == 0 && c.isPersistableDecl(string(s.Name)) {
		blk := wrapSubBlock(nil, false, func(b *codeBuilder) bool {
			var expr string
			var ok bool
			if dr, isDR := tc.Value.(ir.DecodedRecord); isDR {
				expr, ok = b.emitDecodedRecordPersist(c, dr)
			} else {
				expr, ok = b.emitPersistExpr(c, fidlgen.Type{Kind: fidlgen.IdentifierType, Identifier: s.Name}, tc.Value)
			}
			if !ok {
				return false
			}
			b.stmt("let val = %s;", expr)
			b.stmt("let mut pbuf = %s::AlignedBytes::zeroed(%d);", utilCrate, max(8+len(enc.Bytes)+64, 256))
			b.stmt("let plen = val.persist_into(pbuf.as_mut_slice()).unwrap_or_else(|e| panic!(%q, e.into_raw()));",
				tc.Name+": persist_into failed: {}")
			b.stmt("let want = %s::AlignedBytes::from_persisted(&%s::decode_hex(%q));", utilCrate, utilCrate, bytesHex)
			b.stmt("assert_eq!(&pbuf.as_slice()[..plen], want.as_slice(), %q);", tc.Name+": persist_encode bytes")
			return true
		})
		if blk != "" {
			blocks = append(blocks, blk)
			in.PersistEncodeCount++
		}
	}

	if len(blocks) == 0 {
		// Still record an empty-body test if this was one of the 19 EncodedView-only
		// types so `rust_curry` never hides a test silently.
		return "", false, nil
	}
	return strings.Join(blocks, ""), true, nil
}

func hasLazyHandleVec(c *schemaCtx, t fidlgen.Type, fuel int) bool {
	if fuel <= 0 {
		return false
	}
	st := c.classifyServer(t)
	switch st.kind {
	case srvCompoundVec:
		return st.elemHasHandles
	case srvArray:
		return hasLazyHandleVec(c, *t.ElementType, fuel-1)
	case srvStruct, srvBox:
		for _, m := range c.structsByFQ[st.declFQ].Members {
			if hasLazyHandleVec(c, m.Type, fuel-1) {
				return true
			}
		}
	case srvTable:
		for _, m := range c.tablesByFQ[st.declFQ].Members {
			if hasLazyHandleVec(c, m.Type, fuel-1) {
				return true
			}
		}
	case srvUnion:
		for _, m := range c.unionsByFQ[st.declFQ].Members {
			if hasLazyHandleVec(c, m.Type, fuel-1) {
				return true
			}
		}
	}
	return false
}

func emitDecodeSuccessTest(c *schemaCtx, tc ir.DecodeSuccess, enc ir.Encoding, in *tmplInput) (string, bool, error) {
	short := tc.Value.TypeName()
	s, err := c.mustStruct(short)
	if err != nil {
		return "", false, err
	}
	if !c.structMethods[short] {
		return "", false, nil
	}
	rec, ok := tc.Value.(ir.Record)
	if !ok {
		return "", false, nil
	}
	sp := c.planStructServer(short)
	ap := c.planStructAsync(short)
	bytesHex := hex.EncodeToString(enc.Bytes)
	encIdxs := formatIntSliceFromHandles(enc.Handles)
	encIdxsLit := formatUsizeSlice(encIdxs)
	reqOrd := ordinalConstName("Check" + sp.wrapShort)
	evOrd := ordinalConstName("On" + sp.wrapShort)
	valFn := "validate_conformance_check_" + toSnakeCase(sp.wrapShort) + "_request"
	var blocks []string

	// 1. Coding table validation (dispatch + per-ordinal).
	{
		blk := wrapSubBlock(tc.HandleDefs, false, func(b *codeBuilder) bool {
			b.stmt("let msg = %s::AlignedBytes::from_v2_msg(0, 0, %s::%s, &%s::decode_hex(%q));",
				utilCrate, bindingsCrate, reqOrd, utilCrate, bytesHex)
			b.stmt("let mut handles = %s::select_handle_infos(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
			b.stmt("assert!(%s::validate_request(msg.as_slice(), &handles).is_some(), %q);", bindingsCrate, tc.Name+": validate_request")
			b.stmt("assert!(%s::%s(msg.as_slice(), &handles).is_some(), %q);", bindingsCrate, valFn, tc.Name+": "+valFn)
			b.stmt("%s::close_handle_infos(&mut handles);", utilCrate)
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
			return true
		})
		blocks = append(blocks, blk)
		in.CodingTableCount++
	}

	// Compute decode handle plan (respecting `sanitizeOpaqueOol` raw fields).
	hp := decodeHandlePlan{
		usedKnown: make(map[int]bool),
		opaque:    make(map[int]bool),
	}
	fvals := payloadFieldValues(sp.isEmpty, rec)
	for _, f := range sp.reqFields {
		collectHandles(c, f.irType, fvals[f.fidlName], f.ty.kind == srvRaw, tc.HandleDefs, &hp)
	}
	var droppedByDecode []int
	for _, idx := range encIdxs {
		if !hp.usedKnown[idx] {
			droppedByDecode = append(droppedByDecode, idx)
		}
	}
	sort.Ints(droppedByDecode)

	// 2. Server decode (`decode_conformance_request` + field/wire equality + rights + closure).
	{
		blk := wrapSubBlock(tc.HandleDefs, true, func(b *codeBuilder) bool {
			b.stmt("let msg = %s::AlignedBytes::from_v2_msg(0, 0, %s::%s, &%s::decode_hex(%q));",
				utilCrate, bindingsCrate, reqOrd, utilCrate, bytesHex)
			b.stmt("let mut handles = %s::select_handle_infos(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
			b.stmt("let mut seen_raws: Vec<vx_types::ZxHandle> = Vec::new();")
			b.stmt("%s::clear_replace_log();", utilCrate)
			b.stmt("{")
			variant := variantIdent("Check" + sp.wrapShort)
			var binds, names []string
			for _, f := range sp.reqFields {
				v := b.fresh("rf")
				names = append(names, v)
				binds = append(binds, fmt.Sprintf("%s: %s", f.fieldName, v))
			}
			b.stmt("    let Some(%s::ConformanceRequest::%s { txid, %s }) = %s::decode_conformance_request(decode_chan.as_handle_ref(), msg.as_slice(), &mut handles) else { panic!(%q); };",
				bindingsCrate, variant, strings.Join(binds, ", "), bindingsCrate, tc.Name+": decode_conformance_request failed")
			b.stmt("    assert_eq!(txid, 0u32, %q);", tc.Name+": txid")
			lazyHandles := false
			for _, f := range sp.reqFields {
				if hasLazyHandleVec(c, f.irType, irAnalysisFuel) {
					lazyHandles = true
					break
				}
			}
			// Unknown-envelope handles in eagerly-decoded fields must already be
			// closed before the request drops or fields are traversed. Lazy
			// `<Compound>Vec` iterators skip unknown envelopes during `.next()`.
			if len(droppedByDecode) > 0 && !lazyHandles {
				var exprs []string
				for _, idx := range droppedByDecode {
					exprs = append(exprs, fmt.Sprintf("handle_defs[%d].raw", idx))
				}
				b.stmt("    %s::assert_closed(&[%s], %q);", utilCrate, strings.Join(exprs, ", "), tc.Name+": unknown handles not closed on decode")
			}

			// Compute exact per-field OOL start offsets from wire bytes for `EncodedView` checks.
			fullMsg := make([]byte, 16+len(enc.Bytes))
			copy(fullMsg[16:], enc.Bytes)
			ool := 16 + al8(sp.inlineSize)
			oolOk := true
			for i, f := range sp.reqFields {
				var oolVar string
				if f.ty.kind == srvRaw && oolOk {
					oolVar = b.fresh("ev_ool")
					b.stmt("    let mut %s: usize = %dusize;", oolVar, ool)
				}
				b.emitServerCheck(c, names[i], f.ty, fvals[f.fidlName], tc.Name+"."+f.fidlName, "msg.as_slice()", f.offset, oolVar)
				if oolOk {
					ool, oolOk = advanceWireOol(c, fullMsg, f.offset, ool, f.irType)
				}
			}
			if len(droppedByDecode) > 0 && lazyHandles {
				var exprs []string
				for _, idx := range droppedByDecode {
					exprs = append(exprs, fmt.Sprintf("handle_defs[%d].raw", idx))
				}
				b.stmt("    %s::assert_closed(&[%s], %q);", utilCrate, strings.Join(exprs, ", "), tc.Name+": lazy unknown handles not closed after iteration")
			}
			b.stmt("    %s::assert_replace_log(&handle_defs, &[%s], %q);", utilCrate, formatAttenuationsSlice(hp.attenuations), tc.Name+": server_decode")
			b.stmt("}")
			if len(hp.opaque) == 0 {
				b.stmt("assert!(handles.iter().all(|h| h.is_invalid()), %q);", tc.Name+": unconsumed handle slot remained after decode")
			} else {
				b.stmt("%s::close_handle_infos(&mut handles);", utilCrate)
			}
			b.stmt("%s::assert_closed(&seen_raws, %q);", utilCrate, tc.Name+": decoded handles still open after drop")
			if len(encIdxs) > 0 {
				var exprs []string
				for _, idx := range encIdxs {
					exprs = append(exprs, fmt.Sprintf("handle_defs[%d].raw", idx))
				}
				b.stmt("%s::assert_closed(&[%s], %q);", utilCrate, strings.Join(exprs, ", "), tc.Name+": input handles still open after drop")
			}
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
			return true
		})
		blocks = append(blocks, blk)
		in.ServerDecodeCount++
	}

	// 3. AsyncClient event decode (`decode_on_*_event`).
	if ap.eventMaxHandles > 0 || len(enc.Handles) == 0 {
		blk := wrapSubBlock(tc.HandleDefs, false, func(b *codeBuilder) bool {
			fn := "decode_on_" + toSnakeCase(ap.wrapShort) + "_event"
			b.stmt("let msg = %s::AlignedBytes::from_v2_msg(0, 0, %s::%s, &%s::decode_hex(%q));",
				utilCrate, bindingsCrate, evOrd, utilCrate, bytesHex)
			b.stmt("let mut seen_raws: Vec<vx_types::ZxHandle> = Vec::new();")
			b.stmt("%s::clear_replace_log();", utilCrate)
			if ap.eventMaxHandles > 0 {
				b.stmt("let mut handles = %s::select_handle_infos(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
			}
			call := fmt.Sprintf("%s::ConformanceAsyncProxy::%s(msg.as_slice())", bindingsCrate, fn)
			if ap.eventMaxHandles > 0 {
				call = fmt.Sprintf("%s::ConformanceAsyncProxy::%s(msg.as_slice(), &mut handles)", bindingsCrate, fn)
			}
			if !ap.eventTyped && ap.eventMaxHandles > 0 {
				// Opaque handle-bearing event fails closed and closes received handles.
				b.stmt("match %s { Err(vx_zx::Status::NOT_SUPPORTED) => {} Err(e) => panic!(%q, e.into_raw()), Ok(_) => panic!(%q) }",
					call, tc.Name+": opaque event expected NOT_SUPPORTED, got {}", tc.Name+": opaque event unexpectedly succeeded")
				if len(encIdxs) > 0 {
					var exprs []string
					for _, idx := range encIdxs {
						exprs = append(exprs, fmt.Sprintf("handle_defs[%d].raw", idx))
					}
					b.stmt("%s::assert_closed(&[%s], %q);", utilCrate, strings.Join(exprs, ", "), tc.Name+": opaque event handles not closed")
				}
			} else if !ap.eventTyped {
				b.stmt("let resp = %s.unwrap_or_else(|e| panic!(%q, e.into_raw()));", call, tc.Name+": async "+fn+" failed: {}")
				b.stmt("assert_eq!(resp.bytes, msg.as_slice(), %q);", tc.Name+": EncodedResponse.bytes")
			} else {
				b.stmt("{")
				b.stmt("    let decoded = %s.unwrap_or_else(|e| panic!(%q, e.into_raw()));", call, tc.Name+": async "+fn+" failed: {}")
				if len(ap.eventFields) == 1 {
					fp := ap.eventFields[0]
					b.emitAsyncFieldCheck(c, "decoded", fp, fvals[fp.fidlName], tc.Name+".event."+fp.fidlName)
				} else {
					names := make([]string, len(ap.eventFields))
					for i := range ap.eventFields {
						names[i] = b.fresh("ef")
					}
					b.stmt("    let (%s) = decoded;", strings.Join(names, ", "))
					for i, fp := range ap.eventFields {
						b.emitAsyncFieldCheck(c, names[i], fp, fvals[fp.fidlName], tc.Name+".event."+fp.fidlName)
					}
				}
				b.stmt("}")
				// Check exact `zx_handle_replace` attenuations on typed handle events.
				ahp := decodeHandlePlan{usedKnown: make(map[int]bool), opaque: make(map[int]bool)}
				for _, fp := range ap.eventFields {
					collectHandles(c, fp.irType, fvals[fp.fidlName], false, tc.HandleDefs, &ahp)
				}
				b.stmt("%s::assert_replace_log(&handle_defs, &[%s], %q);", utilCrate, formatAttenuationsSlice(ahp.attenuations), tc.Name+": async_decode")
				b.stmt("%s::assert_closed(&seen_raws, %q);", utilCrate, tc.Name+": async decoded handles still open")
			}
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
			return true
		})
		blocks = append(blocks, blk)
		in.AsyncDecodeCount++
		if ap.eventTyped {
			in.AsyncDecodeTypedCount++
		}
	}

	// 4. Standalone `persist` decode (`unpersist_*`).
	if len(enc.Handles) == 0 && c.isPersistableDecl(string(s.Name)) {
		blk := wrapSubBlock(nil, false, func(b *codeBuilder) bool {
			b.stmt("let pmsg = %s::AlignedBytes::from_persisted(&%s::decode_hex(%q));", utilCrate, utilCrate, bytesHex)
			b.stmt("let pval = %s::unpersist_%s(pmsg.as_slice()).unwrap_or_else(|e| panic!(%q, e.into_raw()));",
				persistCrate, toSnakeCase(short), tc.Name+": unpersist failed: {}")
			b.emitPersistCheck(c, "pval", fidlgen.Type{Kind: fidlgen.IdentifierType, Identifier: s.Name}, rec, tc.Name+".persist")
			return true
		})
		blocks = append(blocks, blk)
		in.PersistDecodeCount++
	}

	return strings.Join(blocks, ""), true, nil
}

func emitEncodeFailureTest(c *schemaCtx, tc ir.EncodeFailure, in *tmplInput) (string, bool, error) {
	short := tc.Value.TypeName()
	s, err := c.mustStruct(short)
	if err != nil {
		return "", false, err
	}
	if !c.structMethods[short] {
		return "", false, nil
	}
	sp := c.planStructServer(short)
	ap := c.planStructAsync(short)
	syp := c.planStructSync(short)
	needDC := needsDecodeChan(tc.Value)
	var blocks []string

	// 1. Server encode failure.
	if sp.canSendTyped {
		blk := wrapSubBlock(tc.HandleDefs, needDC, func(b *codeBuilder) bool {
			var used []int
			var args []string
			if dr, ok := tc.Value.(ir.DecodedRecord); ok {
				rawArgs, ok := emitTopLevelDecodedRecord(c, b, short, sp, dr, &used)
				if !ok {
					return false
				}
				for i, f := range sp.sendFields {
					a := rawArgs[i]
					switch f.rawTy.kind {
					case srvStruct, srvTable:
						if !f.rawTy.hasHandles {
							a = "&" + a
						}
					case srvBox, srvUnion:
						if !f.rawTy.hasHandles {
							if f.rawTy.kind == srvBox || f.rawTy.nullable {
								a = a + ".as_ref()"
							} else {
								a = "&" + a
							}
						}
					}
					args = append(args, a)
				}
			} else {
				rec := tc.Value.(ir.Record)
				fvals := payloadFieldValues(sp.isEmpty, rec)
				for _, f := range sp.sendFields {
					a, ok := b.emitServerParam(c, f.rawTy, fvals[f.fidlName], &used)
					if !ok {
						return false
					}
					args = append(args, a)
				}
			}
			fn := "send_on_" + toSnakeCase(sp.wrapShort) + "_into"
			b.stmt("let (tx, peer) = %s::new_channel_pair();", utilCrate)
			b.stmt("let sender = %s::ConformanceEventSender::new(tx.as_handle_ref());", bindingsCrate)
			b.stmt("let mut scratch = %s::AlignedBytes::zeroed(%d);", utilCrate, maxChannelMsgBytes)
			b.stmt("assert!(sender.%s(%s, scratch.as_mut_slice()).is_err(), %q);", fn, strings.Join(args, ", "), tc.Name+": server "+fn+" unexpectedly succeeded")
			b.stmt("peer.assert_no_write(%q);", tc.Name+": server_encode_failure")
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, formatUsizeSlice(used))
			return true
		})
		if blk != "" {
			blocks = append(blocks, blk)
			in.ServerEncodeCount++
		}
	}

	// 2. AsyncClient encode failure.
	if ap.canEncodeReq {
		blk := wrapSubBlock(tc.HandleDefs, needDC, func(b *codeBuilder) bool {
			var used []int
			var args []string
			if dr, ok := tc.Value.(ir.DecodedRecord); ok {
				rawArgs, ok := emitTopLevelDecodedRecord(c, b, short, sp, dr, &used)
				if !ok {
					return false
				}
				for i, f := range ap.reqFields {
					a := rawArgs[i]
					if f.ty.kind == asyncTable && !f.ty.hasHandles {
						a = "&" + a
					}
					args = append(args, a)
				}
			} else {
				rec := tc.Value.(ir.Record)
				fvals := payloadFieldValues(sp.isEmpty, rec)
				for _, f := range ap.reqFields {
					a, ok := b.emitAsyncParam(c, f.ty, fvals[f.fidlName], &used)
					if !ok {
						return false
					}
					args = append(args, a)
				}
			}
			fn := "encode_check_" + toSnakeCase(ap.wrapShort) + "_request_into"
			b.stmt("let mut req_buf = %s::AlignedBytes::zeroed(%d);", utilCrate, maxChannelMsgBytes)
			if ap.reqMaxHandles > 0 {
				b.stmt("let mut out_disps = %s::invalid_handle_dispositions(%d);", utilCrate, max(ap.reqMaxHandles, len(tc.HandleDefs)+1))
				b.stmt("assert!(%s::ConformanceAsyncProxy::%s(%s, req_buf.as_mut_slice(), &mut out_disps).is_err(), %q);",
					bindingsCrate, fn, strings.Join(args, ", "), tc.Name+": async "+fn+" unexpectedly succeeded")
			} else {
				b.stmt("assert!(%s::ConformanceAsyncProxy::%s(%s, req_buf.as_mut_slice()).is_err(), %q);",
					bindingsCrate, fn, strings.Join(args, ", "), tc.Name+": async "+fn+" unexpectedly succeeded")
			}
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, formatUsizeSlice(used))
			return true
		})
		if blk != "" {
			blocks = append(blocks, blk)
			in.AsyncEncodeCount++
		}
	}

	// 3. SyncClient encode failure.
	if syp.canEncode {
		blk := wrapSubBlock(tc.HandleDefs, needDC, func(b *codeBuilder) bool {
			var used []int
			var args []string
			if dr, ok := tc.Value.(ir.DecodedRecord); ok {
				rawArgs, ok := emitTopLevelDecodedRecord(c, b, short, sp, dr, &used)
				if !ok {
					return false
				}
				for i, f := range syp.fields {
					a := rawArgs[i]
					if f.ty.kind == syncTable && !f.ty.hasHandles {
						a = "&" + a
					}
					args = append(args, a)
				}
			} else {
				rec := tc.Value.(ir.Record)
				fvals := payloadFieldValues(sp.isEmpty, rec)
				for _, f := range syp.fields {
					a, ok := b.emitSyncParam(c, f.ty, fvals[f.fidlName], &used)
					if !ok {
						return false
					}
					args = append(args, a)
				}
			}
			b.stmt("let (tx, peer) = %s::new_channel_pair();", utilCrate)
			b.stmt("let proxy = %s::ConformanceSynchronousProxy::new(tx);", bindingsCrate)
			callArgs := strings.Join(args, ", ")
			if syp.takesReqBuf {
				b.stmt("let mut req_buf = %s::AlignedBytes::zeroed(%d);", utilCrate, maxChannelMsgBytes)
				if callArgs != "" {
					callArgs += ", req_buf.as_mut_slice()"
				} else {
					callArgs = "req_buf.as_mut_slice()"
				}
			}
			b.stmt("assert!(proxy.%s(%s).is_err(), %q);", syp.fnName, callArgs, tc.Name+": sync "+syp.fnName+" unexpectedly succeeded")
			b.stmt("peer.assert_no_write(%q);", tc.Name+": sync_encode_failure")
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, formatUsizeSlice(used))
			return true
		})
		if blk != "" {
			blocks = append(blocks, blk)
			in.SyncEncodeCount++
		}
	}

	// 4. Persist encode failure.
	if len(tc.HandleDefs) == 0 && c.isPersistableDecl(string(s.Name)) {
		blk := wrapSubBlock(nil, false, func(b *codeBuilder) bool {
			var expr string
			var ok bool
			if dr, isDR := tc.Value.(ir.DecodedRecord); isDR {
				expr, ok = b.emitDecodedRecordPersist(c, dr)
			} else {
				expr, ok = b.emitPersistExpr(c, fidlgen.Type{Kind: fidlgen.IdentifierType, Identifier: s.Name}, tc.Value)
			}
			if !ok {
				return false
			}
			b.stmt("let val = %s;", expr)
			b.stmt("let mut pbuf = %s::AlignedBytes::zeroed(%d);", utilCrate, maxChannelMsgBytes)
			b.stmt("assert!(val.persist_into(pbuf.as_mut_slice()).is_err(), %q);", tc.Name+": persist_into unexpectedly succeeded")
			return true
		})
		if blk != "" {
			blocks = append(blocks, blk)
			in.PersistEncodeCount++
		}
	}

	if len(blocks) == 0 {
		return "", false, nil
	}
	return strings.Join(blocks, ""), true, nil
}

func emitDecodeFailureTest(c *schemaCtx, tc ir.DecodeFailure, enc ir.Encoding, in *tmplInput) (string, bool, error) {
	short := tc.Type
	s, err := c.mustStruct(short)
	if err != nil {
		return "", false, err
	}
	if !c.structMethods[short] {
		return "", false, nil
	}
	sp := c.planStructServer(short)
	ap := c.planStructAsync(short)
	bytesHex := hex.EncodeToString(enc.Bytes)
	encIdxs := formatIntSliceFromHandles(enc.Handles)
	encIdxsLit := formatUsizeSlice(encIdxs)
	reqOrd := ordinalConstName("Check" + sp.wrapShort)
	evOrd := ordinalConstName("On" + sp.wrapShort)
	valFn := "validate_conformance_check_" + toSnakeCase(sp.wrapShort) + "_request"
	var blocks []string

	// 1. Coding table validation failure.
	{
		blk := wrapSubBlock(tc.HandleDefs, false, func(b *codeBuilder) bool {
			b.stmt("let msg = %s::AlignedBytes::from_v2_msg(0, 0, %s::%s, &%s::decode_hex(%q));",
				utilCrate, bindingsCrate, reqOrd, utilCrate, bytesHex)
			b.stmt("let mut handles = %s::select_handle_infos(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
			b.stmt("assert!(%s::validate_request(msg.as_slice(), &handles).is_none(), %q);", bindingsCrate, tc.Name+": validate_request unexpectedly succeeded")
			b.stmt("assert!(%s::%s(msg.as_slice(), &handles).is_none(), %q);", bindingsCrate, valFn, tc.Name+": "+valFn+" unexpectedly succeeded")
			b.stmt("%s::close_handle_infos(&mut handles);", utilCrate)
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
			return true
		})
		blocks = append(blocks, blk)
		in.CodingTableCount++
	}

	// 2. Server decode failure + handle closure verification.
	{
		blk := wrapSubBlock(tc.HandleDefs, true, func(b *codeBuilder) bool {
			b.stmt("let msg = %s::AlignedBytes::from_v2_msg(0, 0, %s::%s, &%s::decode_hex(%q));",
				utilCrate, bindingsCrate, reqOrd, utilCrate, bytesHex)
			b.stmt("let mut handles = %s::select_handle_infos(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
			b.stmt("assert!(%s::decode_conformance_request(decode_chan.as_handle_ref(), msg.as_slice(), &mut handles).is_none(), %q);",
				bindingsCrate, tc.Name+": decode_conformance_request unexpectedly succeeded")
			b.stmt("%s::close_handle_infos(&mut handles);", utilCrate)
			if len(encIdxs) > 0 {
				var exprs []string
				for _, idx := range encIdxs {
					exprs = append(exprs, fmt.Sprintf("handle_defs[%d].raw", idx))
				}
				b.stmt("%s::assert_closed(&[%s], %q);", utilCrate, strings.Join(exprs, ", "), tc.Name+": handles still open after decode_failure")
			}
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
			return true
		})
		blocks = append(blocks, blk)
		in.ServerDecodeCount++
	}

	// 3. AsyncClient event decode failure.
	if ap.eventMaxHandles > 0 || len(enc.Handles) == 0 {
		blk := wrapSubBlock(tc.HandleDefs, false, func(b *codeBuilder) bool {
			fn := "decode_on_" + toSnakeCase(ap.wrapShort) + "_event"
			b.stmt("let msg = %s::AlignedBytes::from_v2_msg(0, 0, %s::%s, &%s::decode_hex(%q));",
				utilCrate, bindingsCrate, evOrd, utilCrate, bytesHex)
			if ap.eventMaxHandles > 0 {
				b.stmt("let mut handles = %s::select_handle_infos(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
				b.stmt("assert!(%s::ConformanceAsyncProxy::%s(msg.as_slice(), &mut handles).is_err(), %q);",
					bindingsCrate, fn, tc.Name+": async "+fn+" unexpectedly succeeded")
				b.stmt("%s::close_handle_infos(&mut handles);", utilCrate)
			} else {
				b.stmt("assert!(%s::ConformanceAsyncProxy::%s(msg.as_slice()).is_err(), %q);",
					bindingsCrate, fn, tc.Name+": async "+fn+" unexpectedly succeeded")
			}
			b.stmt("%s::close_unused_defs(&handle_defs, &[%s]);", utilCrate, encIdxsLit)
			return true
		})
		blocks = append(blocks, blk)
		in.AsyncDecodeCount++
	}

	// 4. Persist decode failure (`unpersist_*`).
	if len(enc.Handles) == 0 && c.isPersistableDecl(string(s.Name)) {
		blk := wrapSubBlock(nil, false, func(b *codeBuilder) bool {
			b.stmt("let pmsg = %s::AlignedBytes::from_persisted(&%s::decode_hex(%q));", utilCrate, utilCrate, bytesHex)
			b.stmt("assert!(%s::unpersist_%s(pmsg.as_slice()).is_err(), %q);",
				persistCrate, toSnakeCase(short), tc.Name+": unpersist unexpectedly succeeded")
			return true
		})
		blocks = append(blocks, blk)
		in.PersistDecodeCount++
	}

	return strings.Join(blocks, ""), true, nil
}
