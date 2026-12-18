// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package lean_curry

import (
	"bytes"
	_ "embed"
	"encoding/binary"
	"encoding/hex"
	"fmt"
	"math"
	"sort"
	"strconv"
	"strings"
	"text/template"

	"go.fuchsia.dev/fuchsia/tools/fidl/gidl/lib/config"
	"go.fuchsia.dev/fuchsia/tools/fidl/gidl/lib/ir"
	"go.fuchsia.dev/fuchsia/tools/fidl/gidl/lib/mixer"
	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgen"
)

const (
	// Keep each generated Lean list small so elaboration stays well within
	// default maxRecDepth and maxHeartbeats on the full conformance suite.
	casesPerChunk = 20

	// Base for deterministic non-zero synthetic Zircon handle values.
	syntheticHandleBase uint32 = 0x100
)

var (
	//go:embed conformance.tmpl
	conformanceTmplText string

	conformanceTmpl = template.Must(template.New("conformanceTmpl").Parse(conformanceTmplText))
)

type conformanceTmplInput struct {
	EncodeSuccessChunks []caseChunk[encodeSuccessCase]
	DecodeSuccessChunks []caseChunk[decodeSuccessCase]
	EncodeFailureChunks []caseChunk[encodeFailureCase]
	DecodeFailureChunks []caseChunk[decodeFailureCase]
	EncodeSuccessExpr   string
	DecodeSuccessExpr   string
	EncodeFailureExpr   string
	DecodeFailureExpr   string
}

type caseChunk[T any] struct {
	Name  string
	Cases []T
}

type encodeSuccessCase struct {
	Name              string
	TypeName          string
	Value             string
	BytesHex          string
	Handles           string
	CheckHandleRights bool
}

type decodeSuccessCase struct {
	Name        string
	TypeName    string
	BytesHex    string
	Handles     string
	Value       string
	DropUnknown bool
}

type encodeFailureCase struct {
	Name         string
	TypeName     string
	Value        string
	ExpectedErrs string
}

type decodeFailureCase struct {
	Name         string
	TypeName     string
	BytesHex     string
	Handles      string
	ExpectedErrs string
}

type generator struct {
	fidl    fidlgen.Root
	schema  mixer.Schema
	structs map[string][]fidlgen.StructMember
	tables  map[string]map[string]uint64
	unions  map[string]map[string]uint64
}

func newGenerator(fidl fidlgen.Root) *generator {
	structs := make(map[string][]fidlgen.StructMember, len(fidl.Structs))
	for _, s := range fidl.Structs {
		members := append([]fidlgen.StructMember(nil), s.Members...)
		sort.SliceStable(members, func(i, j int) bool {
			return members[i].FieldShapeV2.Offset < members[j].FieldShapeV2.Offset
		})
		structs[string(s.Name)] = members
	}
	tables := make(map[string]map[string]uint64, len(fidl.Tables))
	for _, t := range fidl.Tables {
		byName := make(map[string]uint64, len(t.Members))
		for _, m := range t.Members {
			byName[string(m.Name)] = uint64(m.Ordinal)
		}
		tables[string(t.Name)] = byName
	}
	unions := make(map[string]map[string]uint64, len(fidl.Unions))
	for _, u := range fidl.Unions {
		byName := make(map[string]uint64, len(u.Members))
		for _, m := range u.Members {
			byName[string(m.Name)] = uint64(m.Ordinal)
		}
		unions[string(u.Name)] = byName
	}
	return &generator{
		fidl:    fidl,
		schema:  mixer.BuildSchema(fidl),
		structs: structs,
		tables:  tables,
		unions:  unions,
	}
}

// GenerateConformanceTests generates Lean 4 conformance tests targeting
// `Sdk.Vx.Tcb.Fidl.Schema` and `Sdk.Vx.Specs.Fidl.Encoder`.
func GenerateConformanceTests(gidl ir.All, fidl fidlgen.Root, _ config.GeneratorConfig) ([]byte, error) {
	g := newGenerator(fidl)
	encOk, err := g.encodeSuccessCases(gidl.EncodeSuccess)
	if err != nil {
		return nil, err
	}
	decOk, err := g.decodeSuccessCases(gidl.DecodeSuccess)
	if err != nil {
		return nil, err
	}
	encFail, err := g.encodeFailureCases(gidl.EncodeFailure)
	if err != nil {
		return nil, err
	}
	decFail, err := g.decodeFailureCases(gidl.DecodeFailure)
	if err != nil {
		return nil, err
	}
	encOkChunks, encOkExpr := chunkCases("encodeSuccess", encOk)
	decOkChunks, decOkExpr := chunkCases("decodeSuccess", decOk)
	encFailChunks, encFailExpr := chunkCases("encodeFailure", encFail)
	decFailChunks, decFailExpr := chunkCases("decodeFailure", decFail)

	input := conformanceTmplInput{
		EncodeSuccessChunks: encOkChunks,
		DecodeSuccessChunks: decOkChunks,
		EncodeFailureChunks: encFailChunks,
		DecodeFailureChunks: decFailChunks,
		EncodeSuccessExpr:   encOkExpr,
		DecodeSuccessExpr:   decOkExpr,
		EncodeFailureExpr:   encFailExpr,
		DecodeFailureExpr:   decFailExpr,
	}
	var buf bytes.Buffer
	if err := conformanceTmpl.Execute(&buf, input); err != nil {
		return nil, err
	}
	return buf.Bytes(), nil
}

func chunkCases[T any](prefix string, cases []T) ([]caseChunk[T], string) {
	if len(cases) == 0 {
		return nil, "[]"
	}
	var chunks []caseChunk[T]
	var names []string
	for i := 0; i < len(cases); i += casesPerChunk {
		end := i + casesPerChunk
		if end > len(cases) {
			end = len(cases)
		}
		name := fmt.Sprintf("%s_%d", prefix, len(chunks))
		chunks = append(chunks, caseChunk[T]{Name: name, Cases: cases[i:end]})
		names = append(names, name)
	}
	if len(names) == 1 {
		return chunks, names[0]
	}
	return chunks, fmt.Sprintf("[%s].flatten", strings.Join(names, ", "))
}

func (g *generator) encodeSuccessCases(cases []ir.EncodeSuccess) ([]encodeSuccessCase, error) {
	var out []encodeSuccessCase
	for _, tc := range cases {
		decl, err := g.schema.ExtractDeclarationEncodeSuccess(tc.Value, tc.HandleDefs)
		if err != nil {
			return nil, fmt.Errorf("encode success %s: %w", tc.Name, err)
		}
		var hasUnknown bool
		valExpr, err := g.visit(tc.Value, decl, tc.HandleDefs, &hasUnknown)
		if err != nil {
			return nil, fmt.Errorf("encode success %s: %w", tc.Name, err)
		}
		for _, enc := range tc.Encodings {
			if enc.WireFormat != ir.V2WireFormat {
				continue
			}
			var hs string
			if tc.CheckHandleRights {
				hs, err = buildHandleDispositions(enc.HandleDispositions, tc.HandleDefs)
			} else {
				hs, err = buildHandlesFromDispositions(enc.HandleDispositions, tc.HandleDefs)
			}
			if err != nil {
				return nil, fmt.Errorf("encode success %s: %w", tc.Name, err)
			}
			out = append(out, encodeSuccessCase{
				Name:              strconv.Quote(tc.Name),
				TypeName:          strconv.Quote(decl.Name()),
				Value:             valExpr,
				BytesHex:          strconv.Quote(hex.EncodeToString(enc.Bytes)),
				Handles:           hs,
				CheckHandleRights: tc.CheckHandleRights,
			})
		}
	}
	return out, nil
}

func (g *generator) decodeSuccessCases(cases []ir.DecodeSuccess) ([]decodeSuccessCase, error) {
	var out []decodeSuccessCase
	for _, tc := range cases {
		decl, err := g.schema.ExtractDeclaration(tc.Value, tc.HandleDefs)
		if err != nil {
			return nil, fmt.Errorf("decode success %s: %w", tc.Name, err)
		}
		var hasUnknown bool
		valExpr, err := g.visit(tc.Value, decl, tc.HandleDefs, &hasUnknown)
		if err != nil {
			return nil, fmt.Errorf("decode success %s: %w", tc.Name, err)
		}
		for _, enc := range tc.Encodings {
			if enc.WireFormat != ir.V2WireFormat {
				continue
			}
			hs, err := buildHandlesFromDefs(enc.Handles, tc.HandleDefs)
			if err != nil {
				return nil, fmt.Errorf("decode success %s: %w", tc.Name, err)
			}
			out = append(out, decodeSuccessCase{
				Name:        strconv.Quote(tc.Name),
				TypeName:    strconv.Quote(decl.Name()),
				BytesHex:    strconv.Quote(hex.EncodeToString(enc.Bytes)),
				Handles:     hs,
				Value:       valExpr,
				DropUnknown: !hasUnknown,
			})
		}
	}
	return out, nil
}

func (g *generator) encodeFailureCases(cases []ir.EncodeFailure) ([]encodeFailureCase, error) {
	var out []encodeFailureCase
	for _, tc := range cases {
		decl, err := g.schema.ExtractDeclarationUnsafe(tc.Value)
		if err != nil {
			return nil, fmt.Errorf("encode failure %s: %w", tc.Name, err)
		}
		var hasUnknown bool
		valExpr, err := g.visit(tc.Value, decl, tc.HandleDefs, &hasUnknown)
		if err != nil {
			return nil, fmt.Errorf("encode failure %s: %w", tc.Name, err)
		}
		errs, err := schemaErrorList(tc.Err)
		if err != nil {
			return nil, fmt.Errorf("encode failure %s: %w", tc.Name, err)
		}
		out = append(out, encodeFailureCase{
			Name:         strconv.Quote(tc.Name),
			TypeName:     strconv.Quote(decl.Name()),
			Value:        valExpr,
			ExpectedErrs: errs,
		})
	}
	return out, nil
}

func (g *generator) decodeFailureCases(cases []ir.DecodeFailure) ([]decodeFailureCase, error) {
	var out []decodeFailureCase
	for _, tc := range cases {
		decl, err := g.schema.ExtractDeclarationByName(tc.Type)
		if err != nil {
			return nil, fmt.Errorf("decode failure %s: %w", tc.Name, err)
		}
		errs, err := schemaErrorList(tc.Err)
		if err != nil {
			return nil, fmt.Errorf("decode failure %s: %w", tc.Name, err)
		}
		for _, enc := range tc.Encodings {
			if enc.WireFormat != ir.V2WireFormat {
				continue
			}
			hs, err := buildHandlesFromDefs(enc.Handles, tc.HandleDefs)
			if err != nil {
				return nil, fmt.Errorf("decode failure %s: %w", tc.Name, err)
			}
			out = append(out, decodeFailureCase{
				Name:         strconv.Quote(tc.Name),
				TypeName:     strconv.Quote(decl.Name()),
				BytesHex:     strconv.Quote(hex.EncodeToString(enc.Bytes)),
				Handles:      hs,
				ExpectedErrs: errs,
			})
		}
	}
	return out, nil
}

func (g *generator) visit(value ir.Value, decl mixer.Declaration, handleDefs []ir.HandleDef, hasUnknown *bool) (string, error) {
	if dr, ok := value.(ir.DecodedRecord); ok {
		if dr.Encoding.WireFormat != ir.V2WireFormat {
			return "", fmt.Errorf("unsupported wire format %q in decode()", dr.Encoding.WireFormat)
		}
		typeName := fmt.Sprintf("%s/%s", g.fidl.Name, dr.Type)
		if nd, ok := decl.(mixer.NamedDeclaration); ok {
			typeName = nd.Name()
		}
		hs, err := buildHandlesFromDefs(dr.Encoding.Handles, handleDefs)
		if err != nil {
			return "", err
		}
		return fmt.Sprintf(".decode %s %s %s",
			strconv.Quote(typeName),
			strconv.Quote(hex.EncodeToString(dr.Encoding.Bytes)),
			hs), nil
	}
	if value == nil {
		return ".null", nil
	}

	switch d := decl.(type) {
	case *mixer.BoolDecl:
		v, ok := value.(bool)
		if !ok {
			return "", fmt.Errorf("expected bool, got %T", value)
		}
		if v {
			return ".bool true", nil
		}
		return ".bool false", nil
	case *mixer.IntegerDecl:
		ctor, lit, err := formatIntBits(value, d.Subtype())
		if err != nil {
			return "", err
		}
		return fmt.Sprintf(".%s %s", ctor, lit), nil
	case *mixer.FloatDecl:
		return formatFloatBits(value, d.Subtype())
	case *mixer.EnumDecl:
		return g.visit(value, &d.Underlying, handleDefs, hasUnknown)
	case *mixer.BitsDecl:
		return g.visit(value, &d.Underlying, handleDefs, hasUnknown)
	case *mixer.StringDecl:
		s, ok := value.(string)
		if !ok {
			return "", fmt.Errorf("expected string, got %T", value)
		}
		return fmt.Sprintf(".str %s", strconv.Quote(hex.EncodeToString([]byte(s)))), nil
	case *mixer.HandleDecl, *mixer.ClientEndDecl, *mixer.ServerEndDecl:
		h, err := formatHandleValue(value, handleDefs)
		if err != nil {
			return "", err
		}
		return fmt.Sprintf(".handle (%s)", h), nil
	case *mixer.VectorDecl:
		elems, ok := value.([]ir.Value)
		if !ok {
			return "", fmt.Errorf("expected slice for vector, got %T", value)
		}
		if bs, ok := tryUint8Slice(elems, d.Elem()); ok {
			return fmt.Sprintf(".byteVec %s", strconv.Quote(hex.EncodeToString(bs))), nil
		}
		items, err := g.visitList(elems, d.Elem(), handleDefs, hasUnknown)
		if err != nil {
			return "", err
		}
		return fmt.Sprintf(".vector [%s]", strings.Join(items, ", ")), nil
	case *mixer.ArrayDecl:
		elems, ok := value.([]ir.Value)
		if !ok {
			return "", fmt.Errorf("expected slice for array, got %T", value)
		}
		if bs, ok := tryUint8Slice(elems, d.Elem()); ok {
			return fmt.Sprintf(".byteArray %s", strconv.Quote(hex.EncodeToString(bs))), nil
		}
		items, err := g.visitList(elems, d.Elem(), handleDefs, hasUnknown)
		if err != nil {
			return "", err
		}
		return fmt.Sprintf(".array [%s]", strings.Join(items, ", ")), nil
	case *mixer.StructDecl:
		rec, ok := value.(ir.Record)
		if !ok {
			return "", fmt.Errorf("expected record for struct %s, got %T", d.Name(), value)
		}
		present := make(map[string]ir.Value, len(rec.Fields))
		for _, f := range rec.Fields {
			if !f.Key.IsKnown() {
				return "", fmt.Errorf("unknown field ordinal %d on struct %s", f.Key.UnknownOrdinal, d.Name())
			}
			present[f.Key.Name] = f.Value
		}
		members, ok := g.structs[d.Name()]
		if !ok {
			return "", fmt.Errorf("missing struct declaration %s", d.Name())
		}
		fields := make([]string, 0, len(members))
		for _, m := range members {
			name := string(m.Name)
			fdecl := d.Field(name)
			var expr string
			var err error
			if fv, exists := present[name]; exists {
				expr, err = g.visit(fv, fdecl, handleDefs, hasUnknown)
			} else {
				expr, err = g.defaultValue(fdecl)
			}
			if err != nil {
				return "", fmt.Errorf("struct %s.%s: %w", d.Name(), name, err)
			}
			fields = append(fields, expr)
		}
		inner := fmt.Sprintf(".struct [%s]", strings.Join(fields, ", "))
		if d.IsNullable() {
			return fmt.Sprintf(".box (%s)", inner), nil
		}
		return inner, nil
	case *mixer.TableDecl:
		rec, ok := value.(ir.Record)
		if !ok {
			return "", fmt.Errorf("expected record for table %s, got %T", d.Name(), value)
		}
		byName, ok := g.tables[d.Name()]
		if !ok {
			return "", fmt.Errorf("missing table declaration %s", d.Name())
		}
		type tableEntry struct {
			ord  uint64
			expr string
		}
		var entries []tableEntry
		for _, f := range rec.Fields {
			if f.Key.IsUnknown() {
				*hasUnknown = true
				ud, ok := f.Value.(ir.UnknownData)
				if !ok {
					return "", fmt.Errorf("table %s unknown ordinal %d: expected UnknownData, got %T",
						d.Name(), f.Key.UnknownOrdinal, f.Value)
				}
				envExpr, err := formatUnknownEnv(ud, handleDefs)
				if err != nil {
					return "", err
				}
				entries = append(entries, tableEntry{
					ord:  f.Key.UnknownOrdinal,
					expr: fmt.Sprintf(".unknown %d (%s)", f.Key.UnknownOrdinal, envExpr),
				})
				continue
			}
			ord, ok := byName[f.Key.Name]
			if !ok {
				return "", fmt.Errorf("unknown field %q on table %s", f.Key.Name, d.Name())
			}
			fdecl := d.Field(f.Key.Name)
			if f.Value == nil && !fdecl.IsNullable() {
				continue
			}
			vExpr, err := g.visit(f.Value, fdecl, handleDefs, hasUnknown)
			if err != nil {
				return "", fmt.Errorf("table %s.%s: %w", d.Name(), f.Key.Name, err)
			}
			entries = append(entries, tableEntry{
				ord:  ord,
				expr: fmt.Sprintf(".known %d (%s)", ord, vExpr),
			})
		}
		sort.Slice(entries, func(i, j int) bool { return entries[i].ord < entries[j].ord })
		parts := make([]string, len(entries))
		for i, e := range entries {
			parts[i] = e.expr
		}
		return fmt.Sprintf(".table [%s]", strings.Join(parts, ", ")), nil
	case *mixer.UnionDecl:
		rec, ok := value.(ir.Record)
		if !ok {
			return "", fmt.Errorf("expected record for union %s, got %T", d.Name(), value)
		}
		if len(rec.Fields) == 0 {
			return ".null", nil
		}
		if len(rec.Fields) != 1 {
			return "", fmt.Errorf("union %s has %d fields (expected 0 or 1)", d.Name(), len(rec.Fields))
		}
		f := rec.Fields[0]
		if f.Key.IsUnknown() {
			if f.Value == nil {
				return fmt.Sprintf(".unionUnknownDropped %d", f.Key.UnknownOrdinal), nil
			}
			*hasUnknown = true
			ud, ok := f.Value.(ir.UnknownData)
			if !ok {
				return "", fmt.Errorf("union %s unknown ordinal %d: expected UnknownData, got %T",
					d.Name(), f.Key.UnknownOrdinal, f.Value)
			}
			envExpr, err := formatUnknownEnv(ud, handleDefs)
			if err != nil {
				return "", err
			}
			return fmt.Sprintf(".unionUnknown %d (%s)", f.Key.UnknownOrdinal, envExpr), nil
		}
		byName, ok := g.unions[d.Name()]
		if !ok {
			return "", fmt.Errorf("missing union declaration %s", d.Name())
		}
		ord, ok := byName[f.Key.Name]
		if !ok {
			return "", fmt.Errorf("unknown variant %q on union %s", f.Key.Name, d.Name())
		}
		vExpr, err := g.visit(f.Value, d.Field(f.Key.Name), handleDefs, hasUnknown)
		if err != nil {
			return "", fmt.Errorf("union %s.%s: %w", d.Name(), f.Key.Name, err)
		}
		return fmt.Sprintf(".union %d (%s)", ord, vExpr), nil
	default:
		return "", fmt.Errorf("unsupported declaration type %T", decl)
	}
}

func (g *generator) visitList(elems []ir.Value, elemDecl mixer.Declaration, handleDefs []ir.HandleDef, hasUnknown *bool) ([]string, error) {
	items := make([]string, len(elems))
	for i, e := range elems {
		expr, err := g.visit(e, elemDecl, handleDefs, hasUnknown)
		if err != nil {
			return nil, fmt.Errorf("[%d]: %w", i, err)
		}
		items[i] = expr
	}
	return items, nil
}

func (g *generator) defaultValue(decl mixer.Declaration) (string, error) {
	switch d := decl.(type) {
	case *mixer.BoolDecl:
		return ".bool false", nil
	case *mixer.IntegerDecl:
		ctor, lit, err := formatIntBits(uint64(0), d.Subtype())
		if err != nil {
			return "", err
		}
		return fmt.Sprintf(".%s %s", ctor, lit), nil
	case *mixer.FloatDecl:
		return formatFloatBits(float64(0), d.Subtype())
	case *mixer.EnumDecl:
		return g.defaultValue(&d.Underlying)
	case *mixer.BitsDecl:
		return g.defaultValue(&d.Underlying)
	case *mixer.StringDecl:
		if d.IsNullable() {
			return ".null", nil
		}
		return `.str ""`, nil
	case *mixer.VectorDecl:
		if d.IsNullable() {
			return ".null", nil
		}
		if id, ok := d.Elem().(*mixer.IntegerDecl); ok && id.Subtype() == fidlgen.Uint8 {
			return `.byteVec ""`, nil
		}
		return ".vector []", nil
	case *mixer.ArrayDecl:
		if id, ok := d.Elem().(*mixer.IntegerDecl); ok && id.Subtype() == fidlgen.Uint8 {
			return fmt.Sprintf(".byteArray %s", strconv.Quote(strings.Repeat("00", d.Size()))), nil
		}
		elem, err := g.defaultValue(d.Elem())
		if err != nil {
			return "", err
		}
		items := make([]string, d.Size())
		for i := range items {
			items[i] = elem
		}
		return fmt.Sprintf(".array [%s]", strings.Join(items, ", ")), nil
	case *mixer.HandleDecl, *mixer.ClientEndDecl, *mixer.ServerEndDecl:
		return ".null", nil
	case *mixer.StructDecl:
		if d.IsNullable() {
			return ".null", nil
		}
		members, ok := g.structs[d.Name()]
		if !ok {
			return "", fmt.Errorf("missing struct declaration %s", d.Name())
		}
		fields := make([]string, len(members))
		for i, m := range members {
			expr, err := g.defaultValue(d.Field(string(m.Name)))
			if err != nil {
				return "", err
			}
			fields[i] = expr
		}
		return fmt.Sprintf(".struct [%s]", strings.Join(fields, ", ")), nil
	case *mixer.TableDecl:
		return ".table []", nil
	case *mixer.UnionDecl:
		if d.IsNullable() {
			return ".null", nil
		}
		return "", fmt.Errorf("cannot synthesize default for non-optional union %s", d.Name())
	default:
		return "", fmt.Errorf("unsupported default declaration type %T", decl)
	}
}

func tryUint8Slice(elems []ir.Value, elemDecl mixer.Declaration) ([]byte, bool) {
	id, ok := elemDecl.(*mixer.IntegerDecl)
	if !ok || id.Subtype() != fidlgen.Uint8 {
		return nil, false
	}
	bs := make([]byte, len(elems))
	for i, e := range elems {
		v, ok := e.(uint64)
		if !ok || v > math.MaxUint8 {
			return nil, false
		}
		bs[i] = byte(v)
	}
	return bs, true
}

func formatIntBits(value ir.Value, subtype fidlgen.PrimitiveSubtype) (string, string, error) {
	var raw uint64
	switch v := value.(type) {
	case int64:
		raw = uint64(v)
	case uint64:
		raw = v
	default:
		return "", "", fmt.Errorf("expected integer for %s, got %T", subtype, value)
	}
	switch subtype {
	case fidlgen.Int8:
		return "int8", fmt.Sprintf("%d", raw&0xff), nil
	case fidlgen.Uint8:
		return "uint8", fmt.Sprintf("%d", raw&0xff), nil
	case fidlgen.Int16:
		return "int16", fmt.Sprintf("%d", raw&0xffff), nil
	case fidlgen.Uint16:
		return "uint16", fmt.Sprintf("%d", raw&0xffff), nil
	case fidlgen.Int32:
		return "int32", fmt.Sprintf("%d", raw&0xffffffff), nil
	case fidlgen.Uint32:
		return "uint32", fmt.Sprintf("%d", raw&0xffffffff), nil
	case fidlgen.Int64:
		return "int64", fmt.Sprintf("%d", raw), nil
	case fidlgen.Uint64:
		return "uint64", fmt.Sprintf("%d", raw), nil
	default:
		return "", "", fmt.Errorf("unsupported integer subtype %s", subtype)
	}
}

func formatFloatBits(value ir.Value, subtype fidlgen.PrimitiveSubtype) (string, error) {
	var raw uint64
	switch v := value.(type) {
	case ir.RawFloat:
		raw = uint64(v)
	case float64:
		if subtype == fidlgen.Float32 {
			raw = uint64(math.Float32bits(float32(v)))
		} else {
			raw = math.Float64bits(v)
		}
	case int64:
		if subtype == fidlgen.Float32 {
			raw = uint64(math.Float32bits(float32(v)))
		} else {
			raw = math.Float64bits(float64(v))
		}
	case uint64:
		if subtype == fidlgen.Float32 {
			raw = uint64(math.Float32bits(float32(v)))
		} else {
			raw = math.Float64bits(float64(v))
		}
	default:
		return "", fmt.Errorf("expected float for %s, got %T", subtype, value)
	}
	switch subtype {
	case fidlgen.Float32:
		return fmt.Sprintf(".float32 0x%08x", raw&0xffffffff), nil
	case fidlgen.Float64:
		return fmt.Sprintf(".float64 0x%016x", raw), nil
	default:
		return "", fmt.Errorf("unsupported float subtype %s", subtype)
	}
}

func defaultRightsForSubtype(subtype fidlgen.HandleSubtype) (fidlgen.HandleRights, error) {
	var name string
	switch subtype {
	case fidlgen.HandleSubtypeChannel:
		name = "channel_default"
	case fidlgen.HandleSubtypeEvent:
		name = "event_default"
	default:
		return 0, fmt.Errorf("unsupported handle subtype %q", subtype)
	}
	r, ok := ir.HandleRightsByName(name)
	if !ok {
		return 0, fmt.Errorf("missing handle rights constant %q", name)
	}
	return r, nil
}

func formatHandleDef(h ir.Handle, handleDefs []ir.HandleDef) (string, error) {
	idx := int(h)
	if idx < 0 || idx >= len(handleDefs) {
		return "", fmt.Errorf("handle #%d out of range (have %d handle_defs)", h, len(handleDefs))
	}
	hd := handleDefs[idx]
	objType := fidlgen.ObjectTypeFromHandleSubtype(hd.Subtype)
	rights := hd.Rights
	// GIDL stores `same_rights` when a handle_def omits explicit rights; resolve
	// it to the subtype's kernel default rights (matching zx_*_create).
	if rights == fidlgen.HandleRightsSameRights {
		var err error
		rights, err = defaultRightsForSubtype(hd.Subtype)
		if err != nil {
			return "", err
		}
	}
	return fmt.Sprintf("mkH 0x%x %d 0x%x", syntheticHandleBase+uint32(idx), uint32(objType), uint32(rights)), nil
}

func formatHandleValue(value ir.Value, handleDefs []ir.HandleDef) (string, error) {
	switch v := value.(type) {
	case ir.Handle:
		return formatHandleDef(v, handleDefs)
	case ir.RestrictedHandle:
		idx := int(v.Handle)
		if idx < 0 || idx >= len(handleDefs) {
			return "", fmt.Errorf("restricted handle #%d out of range", v.Handle)
		}
		return fmt.Sprintf("mkH 0x%x %d 0x%x", syntheticHandleBase+uint32(idx), uint32(v.Type), uint32(v.Rights)), nil
	default:
		return "", fmt.Errorf("expected handle value, got %T", value)
	}
}

func buildHandlesFromDefs(handles []ir.Handle, handleDefs []ir.HandleDef) (string, error) {
	parts := make([]string, len(handles))
	for i, h := range handles {
		s, err := formatHandleDef(h, handleDefs)
		if err != nil {
			return "", err
		}
		parts[i] = s
	}
	return fmt.Sprintf("[%s]", strings.Join(parts, ", ")), nil
}

func buildHandlesFromDispositions(disps []ir.HandleDisposition, handleDefs []ir.HandleDef) (string, error) {
	parts := make([]string, len(disps))
	for i, d := range disps {
		s, err := formatHandleDef(d.Handle, handleDefs)
		if err != nil {
			return "", err
		}
		parts[i] = s
	}
	return fmt.Sprintf("[%s]", strings.Join(parts, ", ")), nil
}

func buildHandleDispositions(disps []ir.HandleDisposition, handleDefs []ir.HandleDef) (string, error) {
	parts := make([]string, len(disps))
	for i, d := range disps {
		idx := int(d.Handle)
		if idx < 0 || idx >= len(handleDefs) {
			return "", fmt.Errorf("handle disposition #%d out of range", d.Handle)
		}
		parts[i] = fmt.Sprintf("mkH 0x%x %d 0x%x", syntheticHandleBase+uint32(idx), uint32(d.Type), uint32(d.Rights))
	}
	return fmt.Sprintf("[%s]", strings.Join(parts, ", ")), nil
}

func formatUnknownEnv(ud ir.UnknownData, handleDefs []ir.HandleDef) (string, error) {
	hs, err := buildHandlesFromDefs(ud.Handles, handleDefs)
	if err != nil {
		return "", err
	}
	if len(ud.Bytes) <= 4 {
		var padded [4]byte
		copy(padded[:], ud.Bytes)
		word := binary.LittleEndian.Uint32(padded[:])
		return fmt.Sprintf(".inline 0x%08x %s", word, hs), nil
	}
	return fmt.Sprintf(".outOfLine %s %s", strconv.Quote(hex.EncodeToString(ud.Bytes)), hs), nil
}

// gidlErrorToSchemaErrors maps GIDL error codes to acceptable
// `Sdk.Vx.Tcb.Fidl.Schema.SchemaError` constructors.
var gidlErrorToSchemaErrors = map[ir.ErrorCode][]string{
	ir.CountExceedsLimit:                  {".vectorTooLong", ".wire .stringTooLong"},
	ir.EnvelopeBytesExceedMessageLength:   {".wire .tooFewBytes", ".invalidEnvelopeNumBytes"},
	ir.EnvelopeHandlesExceedMessageLength: {".missingHandle", ".invalidEnvelopeNumHandles", ".invalidEnvelopeNumBytes"},
	ir.ExceededMaxOutOfLineDepth:          {".depthExceeded"},
	ir.FlexibleUnionUnknownField:          {".unknownStrictUnionOrdinal"},
	ir.IncorrectHandleType:                {".handleTypeMismatch"},
	ir.InvalidBoolean:                     {".invalidBool"},
	ir.InvalidEmptyStruct:                 {".wire .nonZeroPadding"},
	ir.InvalidHandlePresenceIndicator:     {".wire .invalidPresenceIndicator"},
	ir.InvalidInlineBitInEnvelope:         {".invalidEnvelopeFlags"},
	ir.InvalidInlineMarkerInEnvelope:      {".invalidEnvelopeFlags"},
	ir.InvalidNumBytesInEnvelope:          {".invalidEnvelopeNumBytes", ".invalidEnvelopeFlags", ".wire .tooManyBytes", ".wire .tooFewBytes"},
	ir.InvalidNumHandlesInEnvelope:        {".invalidEnvelopeNumHandles", ".invalidEnvelopeNumBytes", ".wire .unexpectedHandles", ".missingHandle"},
	ir.InvalidPaddingByte:                 {".wire .nonZeroPadding"},
	ir.InvalidPresenceIndicator:           {".wire .invalidPresenceIndicator"},
	ir.MissingRequiredHandleRights:        {".handleRightsMismatch"},
	ir.NonEmptyStringWithNullBody:         {".wire .nonEmptyStringWithNullBody"},
	ir.NonEmptyVectorWithNullBody:         {".nonEmptyVectorWithNullBody", ".wire .invalidPresenceIndicator"},
	ir.NonNullableTypeWithNullValue:       {".wire .nonNullableWithNullValue", ".nonEmptyZeroEnvelope", ".wire .invalidPresenceIndicator"},
	ir.NonResourceUnknownHandles:          {".wire .unexpectedHandles", ".invalidEnvelopeNumHandles"},
	ir.StrictBitsUnknownBit:               {".invalidStrictBits"},
	ir.StrictEnumUnknownValue:             {".invalidStrictEnum"},
	ir.StrictUnionUnknownField:            {".unknownStrictUnionOrdinal"},
	ir.StringCountExceeds32BitLimit:       {".wire .countExceeds32BitLimit"},
	ir.StringNotUtf8:                      {".wire .invalidUtf8"},
	ir.StringTooLong:                      {".wire .stringTooLong"},
	ir.TableCountExceeds32BitLimit:        {".wire .countExceeds32BitLimit"},
	ir.TooFewBytes:                        {".wire .tooFewBytes"},
	ir.TooFewBytesInPrimaryObject:         {".wire .tooFewBytes"},
	ir.TooFewHandles:                      {".missingHandle"},
	ir.TooManyBytesInMessage:              {".wire .tooManyBytes", ".invalidEnvelopeNumBytes"},
	ir.TooManyHandlesInMessage:            {".wire .unexpectedHandles", ".invalidEnvelopeNumHandles"},
	ir.UnexpectedOrdinal:                  {".wire .invalidOrdinal"},
	ir.UnionFieldNotSet:                   {".nonEmptyZeroEnvelope", ".unionOrdinalZeroWithNonNull", ".invalidUnionOrdinal", ".wire .nonNullableWithNullValue"},
	ir.VectorCountExceeds32BitLimit:       {".wire .countExceeds32BitLimit"},
}

func schemaErrorList(code ir.ErrorCode) (string, error) {
	errs, ok := gidlErrorToSchemaErrors[code]
	if !ok {
		return "", fmt.Errorf("no Lean SchemaError mapping for GIDL error code %q", code)
	}
	return fmt.Sprintf("[%s]", strings.Join(errs, ", ")), nil
}
