/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-!
# Inlined Pure-Kernel Proof Helpers for Large `IrConformance.lean` Modules

Provides the `private` `_irc_*` lemma preamble inlined by
`FidlgenCurry.EmitIrConformance` when a FIDL library exceeds
`fastProofThreshold` declarations (`> 48`). Keeping the preamble inlined mirrors
`EmitLeanTableHelpers`: small libraries stay byte-for-byte unchanged, generated
`IrConformance.lean` files need no extra Bazel dependencies (satisfying strict
direct-import checks), `sdk/vx/tcb/fidl/Ir.lean` stays untouched, and every
emitted theorem uses only Lean's standard kernel axioms
(`propext`, `Classical.choice`, `Quot.sound`).
-/

namespace FidlgenCurry.EmitIrConformance

/-- Delimiter separating the raw-JSON-checked `irLibrary` literal from the
    inlined proof-side helpers in large `IrConformance.lean` modules. -/
def fastProofHelpersDelimiter : String :=
  "/-! ### IR Conformance Proof Helpers -/"

/-- Inlined `private` Lean 4 proof helpers emitted after `irLibrary` on the fast
    proof path. Every identifier is prefixed with `_irc_` to prevent collisions
    with FIDL declaration names in the enclosing namespace. -/
def fastProofHelpersText : String := r###"/-! ### IR Conformance Proof Helpers -/

private def _irc_bltBytes : List UInt8 → List UInt8 → Bool
  | [], [] => false
  | [], _ :: _ => true
  | _ :: _, [] => false
  | a :: as, b :: bs =>
    if a.toNat == b.toNat then _irc_bltBytes as bs else a.toNat < b.toNat

private def _irc_slt (a b : String) : Prop :=
  _irc_bltBytes a.toByteArray.data.toList b.toByteArray.data.toList = true

private theorem _irc_bltBytes_irrefl : ∀ xs, _irc_bltBytes xs xs = false
  | [] => rfl
  | _ :: as => by simp [_irc_bltBytes, _irc_bltBytes_irrefl as]

private theorem _irc_bltBytes_trans : ∀ {xs ys zs},
    _irc_bltBytes xs ys = true → _irc_bltBytes ys zs = true → _irc_bltBytes xs zs = true
  | [], [], _, h, _ => by simp [_irc_bltBytes] at h
  | [], _ :: _, [], _, h => by simp [_irc_bltBytes] at h
  | [], _ :: _, _ :: _, _, _ => rfl
  | _ :: _, [], _, h, _ => by simp [_irc_bltBytes] at h
  | _ :: _, _ :: _, [], _, h => by simp [_irc_bltBytes] at h
  | a :: as, b :: bs, c :: cs, h1, h2 => by
    simp only [_irc_bltBytes] at h1 h2 ⊢
    cases hab : (a.toNat == b.toNat) <;> cases hbc : (b.toNat == c.toNat) <;>
      simp only [hab, hbc, Bool.false_eq_true, ↓reduceIte, decide_eq_true_eq] at h1 h2
    · have hac := Nat.lt_trans h1 h2
      have hne : (a.toNat == c.toNat) = false := beq_false_of_ne (Nat.ne_of_lt hac)
      simp [hne, hac]
    · have heq := Nat.eq_of_beq_eq_true hbc
      rw [← heq]; simp [hab, h1]
    · have heq := Nat.eq_of_beq_eq_true hab
      rw [heq]; simp [hbc, h2]
    · have heq := Nat.eq_of_beq_eq_true hab
      rw [heq, hbc]; simp [_irc_bltBytes_trans h1 h2]

private theorem _irc_slt_trans {a b c : String} (h1 : _irc_slt a b) (h2 : _irc_slt b c) :
    _irc_slt a c :=
  _irc_bltBytes_trans h1 h2

private theorem _irc_slt_irrefl (a : String) : ¬ _irc_slt a a := by
  intro h; simp [_irc_slt, _irc_bltBytes_irrefl] at h

private theorem _irc_beq_false_of_slt {a b : String} (h : _irc_slt a b) : (a == b) = false := by
  cases hbeq : (a == b)
  · rfl
  · exact False.elim (_irc_slt_irrefl a (eq_of_beq hbeq ▸ h))

private theorem _irc_beq_false_of_sgt {a b : String} (h : _irc_slt b a) : (a == b) = false := by
  cases hbeq : (a == b)
  · rfl
  · exact False.elim (_irc_slt_irrefl a (eq_of_beq hbeq ▸ h))

private inductive _irc_DSeg (key : α → String) :
    List α → List α → String → String → Prop where
  | one (x : α) (t : List α) : _irc_DSeg key (x :: t) t (key x) (key x)
  | cat {a b c : List α} {lo1 hi1 lo2 hi2 : String}
      (hl : _irc_DSeg key a b lo1 hi1) (hr : _irc_DSeg key b c lo2 hi2) (h : _irc_slt hi1 lo2) :
      _irc_DSeg key a c lo1 hi2

private theorem _irc_DSeg.lo_le_hi {key : α → String} {a b lo hi}
    (h : _irc_DSeg key a b lo hi) : lo = hi ∨ _irc_slt lo hi := by
  induction h with
  | one => exact .inl rfl
  | cat _ _ hlt ihl ihr =>
    right
    rcases ihl with rfl | h1 <;> rcases ihr with rfl | h2
    · exact hlt
    · exact _irc_slt_trans hlt h2
    · exact _irc_slt_trans h1 hlt
    · exact _irc_slt_trans (_irc_slt_trans h1 hlt) h2

private theorem _irc_slt_hi {a b c : String} (h1 : a = b ∨ _irc_slt a b) (h2 : _irc_slt b c) :
    _irc_slt a c :=
  match h1 with | .inl rfl => h2 | .inr h => _irc_slt_trans h h2

private theorem _irc_slt_lo {a b c : String} (h1 : _irc_slt a b) (h2 : b = c ∨ _irc_slt b c) :
    _irc_slt a c :=
  match h2 with | .inl rfl => h1 | .inr h => _irc_slt_trans h1 h

private theorem _irc_DSeg.skip {key : α → String} {a b lo hi}
    (h : _irc_DSeg key a b lo hi) (k : String) (hk : _irc_slt k lo ∨ _irc_slt hi k) :
    a.find? (fun x => key x == k) = b.find? (fun x => key x == k) := by
  induction h with
  | one x t =>
    simp only [List.find?]
    rcases hk with hlt | hgt
    · rw [_irc_beq_false_of_sgt hlt]
    · rw [_irc_beq_false_of_slt hgt]
  | cat hl hr hlt ihl ihr =>
    rcases hk with hk1 | hk2
    · have hk2' := _irc_slt_trans (_irc_slt_lo hk1 hl.lo_le_hi) hlt
      exact (ihl (.inl hk1)).trans (ihr (.inl hk2'))
    · have hk1' := _irc_slt_trans hlt (_irc_slt_hi hr.lo_le_hi hk2)
      exact (ihl (.inr hk1')).trans (ihr (.inr hk2))

private theorem _irc_DSeg.skip_lt {key : α → String} {a b lo hi}
    (h : _irc_DSeg key a b lo hi) {k} (hk : _irc_slt k lo) :
    a.find? (fun x => key x == k) = b.find? (fun x => key x == k) :=
  h.skip k (.inl hk)

private theorem _irc_DSeg.skip_gt {key : α → String} {a b lo hi}
    (h : _irc_DSeg key a b lo hi) {k} (hk : _irc_slt hi k) :
    a.find? (fun x => key x == k) = b.find? (fun x => key x == k) :=
  h.skip k (.inr hk)

private theorem _irc_find_hit {key : α → String} (x : α) (t : List α) :
    (x :: t).find? (fun y => key y == key x) = some x := by
  simp only [List.find?, beq_self_eq_true]

private theorem _irc_contains_of_find_some {xs : List String} {k : String}
    (h : xs.find? (fun x => x == k) = some k) : xs.contains k = true := by
  induction xs with
  | nil => simp [List.find?] at h
  | cons a as ih =>
    simp only [List.find?] at h
    cases hab : (a == k)
    · rw [hab] at h; simp only [List.contains_cons, ih h, Bool.or_true]
    · have heq := eq_of_beq hab; subst heq
      simp only [List.contains_cons, beq_self_eq_true, Bool.true_or]

private inductive _irc_OSeg : String → String → Prop where
  | edge {a b : String} (h : _irc_slt a b) : _irc_OSeg a b
  | trans {a b c : String} (h1 : _irc_OSeg a b) (h2 : _irc_OSeg b c) : _irc_OSeg a c

private theorem _irc_OSeg.toSlt {a b : String} (h : _irc_OSeg a b) : _irc_slt a b := by
  induction h with
  | edge h => exact h
  | trans _ _ h1 h2 => exact _irc_slt_trans h1 h2

private theorem _irc_lookup_0 (lib : IrLibraryDecl) (k : String) (v : IrStructDecl)
    (h0 : lib.structs.find? (fun x => x.name == k) = some v) :
    lib.lookupDecl k = some (.struct v) := by
  simp only [IrLibraryDecl.lookupDecl, h0]

private theorem _irc_lookup_1 (lib : IrLibraryDecl) (k : String) (v : IrTableDecl)
    (h0 : lib.structs.find? (fun x => x.name == k) = none)
    (h1 : lib.tables.find? (fun x => x.name == k) = some v) :
    lib.lookupDecl k = some (.table v) := by
  simp only [IrLibraryDecl.lookupDecl, h0, h1]

private theorem _irc_lookup_2 (lib : IrLibraryDecl) (k : String) (v : IrUnionDecl)
    (h0 : lib.structs.find? (fun x => x.name == k) = none)
    (h1 : lib.tables.find? (fun x => x.name == k) = none)
    (h2 : lib.unions.find? (fun x => x.name == k) = some v) :
    lib.lookupDecl k = some (.union v) := by
  simp only [IrLibraryDecl.lookupDecl, h0, h1, h2]

private theorem _irc_lookup_3 (lib : IrLibraryDecl) (k : String) (v : IrEnumDecl)
    (h0 : lib.structs.find? (fun x => x.name == k) = none)
    (h1 : lib.tables.find? (fun x => x.name == k) = none)
    (h2 : lib.unions.find? (fun x => x.name == k) = none)
    (h3 : lib.enums.find? (fun x => x.name == k) = some v) :
    lib.lookupDecl k = some (.enum v) := by
  simp only [IrLibraryDecl.lookupDecl, h0, h1, h2, h3]

private theorem _irc_lookup_4 (lib : IrLibraryDecl) (k : String) (v : IrBitsDecl)
    (h0 : lib.structs.find? (fun x => x.name == k) = none)
    (h1 : lib.tables.find? (fun x => x.name == k) = none)
    (h2 : lib.unions.find? (fun x => x.name == k) = none)
    (h3 : lib.enums.find? (fun x => x.name == k) = none)
    (h4 : lib.bits.find? (fun x => x.name == k) = some v) :
    lib.lookupDecl k = some (.bits v) := by
  simp only [IrLibraryDecl.lookupDecl, h0, h1, h2, h3, h4]

private theorem _irc_lookup_5 (lib : IrLibraryDecl) (k : String) (v : IrProtocolDecl)
    (h0 : lib.structs.find? (fun x => x.name == k) = none)
    (h1 : lib.tables.find? (fun x => x.name == k) = none)
    (h2 : lib.unions.find? (fun x => x.name == k) = none)
    (h3 : lib.enums.find? (fun x => x.name == k) = none)
    (h4 : lib.bits.find? (fun x => x.name == k) = none)
    (h5 : lib.protocols.find? (fun x => x.name == k) = some v) :
    lib.lookupDecl k = some (.protocol v) := by
  simp only [IrLibraryDecl.lookupDecl, h0, h1, h2, h3, h4, h5]

private theorem _irc_lookup_6 (lib : IrLibraryDecl) (k : String) (v : IrStructDecl)
    (h0 : lib.structs.find? (fun x => x.name == k) = none)
    (h1 : lib.tables.find? (fun x => x.name == k) = none)
    (h2 : lib.unions.find? (fun x => x.name == k) = none)
    (h3 : lib.enums.find? (fun x => x.name == k) = none)
    (h4 : lib.bits.find? (fun x => x.name == k) = none)
    (h5 : lib.protocols.find? (fun x => x.name == k) = none)
    (h6 : lib.depStructs.find? (fun x => x.name == k) = some v) :
    lib.lookupDecl k = some (.struct v) := by
  simp only [IrLibraryDecl.lookupDecl, h0, h1, h2, h3, h4, h5, h6]

private theorem _irc_lookup_7 (lib : IrLibraryDecl) (k : String) (v : IrTableDecl)
    (h0 : lib.structs.find? (fun x => x.name == k) = none)
    (h1 : lib.tables.find? (fun x => x.name == k) = none)
    (h2 : lib.unions.find? (fun x => x.name == k) = none)
    (h3 : lib.enums.find? (fun x => x.name == k) = none)
    (h4 : lib.bits.find? (fun x => x.name == k) = none)
    (h5 : lib.protocols.find? (fun x => x.name == k) = none)
    (h6 : lib.depStructs.find? (fun x => x.name == k) = none)
    (h7 : lib.depTables.find? (fun x => x.name == k) = some v) :
    lib.lookupDecl k = some (.table v) := by
  simp only [IrLibraryDecl.lookupDecl, h0, h1, h2, h3, h4, h5, h6, h7]

private theorem _irc_lookup_8 (lib : IrLibraryDecl) (k : String) (v : IrUnionDecl)
    (h0 : lib.structs.find? (fun x => x.name == k) = none)
    (h1 : lib.tables.find? (fun x => x.name == k) = none)
    (h2 : lib.unions.find? (fun x => x.name == k) = none)
    (h3 : lib.enums.find? (fun x => x.name == k) = none)
    (h4 : lib.bits.find? (fun x => x.name == k) = none)
    (h5 : lib.protocols.find? (fun x => x.name == k) = none)
    (h6 : lib.depStructs.find? (fun x => x.name == k) = none)
    (h7 : lib.depTables.find? (fun x => x.name == k) = none)
    (h8 : lib.depUnions.find? (fun x => x.name == k) = some v) :
    lib.lookupDecl k = some (.union v) := by
  simp only [IrLibraryDecl.lookupDecl, h0, h1, h2, h3, h4, h5, h6, h7, h8]

private theorem _irc_lookup_9 (lib : IrLibraryDecl) (k : String) (v : IrEnumDecl)
    (h0 : lib.structs.find? (fun x => x.name == k) = none)
    (h1 : lib.tables.find? (fun x => x.name == k) = none)
    (h2 : lib.unions.find? (fun x => x.name == k) = none)
    (h3 : lib.enums.find? (fun x => x.name == k) = none)
    (h4 : lib.bits.find? (fun x => x.name == k) = none)
    (h5 : lib.protocols.find? (fun x => x.name == k) = none)
    (h6 : lib.depStructs.find? (fun x => x.name == k) = none)
    (h7 : lib.depTables.find? (fun x => x.name == k) = none)
    (h8 : lib.depUnions.find? (fun x => x.name == k) = none)
    (h9 : lib.depEnums.find? (fun x => x.name == k) = some v) :
    lib.lookupDecl k = some (.enum v) := by
  simp only [IrLibraryDecl.lookupDecl, h0, h1, h2, h3, h4, h5, h6, h7, h8, h9]

private theorem _irc_lookup_10 (lib : IrLibraryDecl) (k : String) (v : IrBitsDecl)
    (h0 : lib.structs.find? (fun x => x.name == k) = none)
    (h1 : lib.tables.find? (fun x => x.name == k) = none)
    (h2 : lib.unions.find? (fun x => x.name == k) = none)
    (h3 : lib.enums.find? (fun x => x.name == k) = none)
    (h4 : lib.bits.find? (fun x => x.name == k) = none)
    (h5 : lib.protocols.find? (fun x => x.name == k) = none)
    (h6 : lib.depStructs.find? (fun x => x.name == k) = none)
    (h7 : lib.depTables.find? (fun x => x.name == k) = none)
    (h8 : lib.depUnions.find? (fun x => x.name == k) = none)
    (h9 : lib.depEnums.find? (fun x => x.name == k) = none)
    (h10 : lib.depBits.find? (fun x => x.name == k) = some v) :
    lib.lookupDecl k = some (.bits v) := by
  simp only [IrLibraryDecl.lookupDecl, h0, h1, h2, h3, h4, h5, h6, h7, h8, h9, h10]

private theorem _irc_lookup_11 (lib : IrLibraryDecl) (k : String)
    (h0 : lib.structs.find? (fun x => x.name == k) = none)
    (h1 : lib.tables.find? (fun x => x.name == k) = none)
    (h2 : lib.unions.find? (fun x => x.name == k) = none)
    (h3 : lib.enums.find? (fun x => x.name == k) = none)
    (h4 : lib.bits.find? (fun x => x.name == k) = none)
    (h5 : lib.protocols.find? (fun x => x.name == k) = none)
    (h6 : lib.depStructs.find? (fun x => x.name == k) = none)
    (h7 : lib.depTables.find? (fun x => x.name == k) = none)
    (h8 : lib.depUnions.find? (fun x => x.name == k) = none)
    (h9 : lib.depEnums.find? (fun x => x.name == k) = none)
    (h10 : lib.depBits.find? (fun x => x.name == k) = none)
    (h11 : lib.externalProtocols.contains k = true) :
    lib.lookupDecl k = some .externalProtocol := by
  simp only [IrLibraryDecl.lookupDecl, h0, h1, h2, h3, h4, h5, h6, h7, h8, h9, h10, h11, ↓reduceIte]

private theorem _irc_mapOpt_congr {α β : Type} {f g : α → Option β} {xs : List α}
    (h : ∀ x, f x = g x) : mapOpt f xs = mapOpt g xs := by
  induction xs with
  | nil => rfl
  | cons x xs ih => simp only [mapOpt, h, ih]

private inductive _irc_MapOk {α β : Type} (f : α → Option β) : List α → List β → Prop where
  | nil : _irc_MapOk f [] []
  | cons {a b as bs} (h1 : f a = some b) (h2 : _irc_MapOk f as bs) :
      _irc_MapOk f (a :: as) (b :: bs)

private theorem _irc_MapOk.to_mapOpt {α β : Type} {f : α → Option β} {xs : List α} {ys : List β}
    (h : _irc_MapOk f xs ys) : mapOpt f xs = some ys := by
  induction h with
  | nil => rfl
  | cons h1 _ ih => simp only [mapOpt, h1, ih]

private theorem _irc_MapOk.to_mapOpt_eq {α β : Type} {f g : α → Option β}
    {xs : List α} {ys : List β} (hfg : ∀ x, g x = f x) (h : _irc_MapOk f xs ys) :
    mapOpt g xs = some ys :=
  (_irc_mapOpt_congr hfg).trans h.to_mapOpt

private theorem _irc_opt_map_some {α β : Type} {f : α → β} {o : Option α} {a : α}
    (h : o = some a) : o.map f = some (f a) := by
  simp only [h, Option.map_some]

private theorem _irc_step_ident {lib fIn fOol name nullable t} (h : fIn name nullable = some t) :
    lowerIrTypeStep lib fIn fOol (.identifier name nullable) = some t := h

private theorem _irc_step_vector {lib fIn fOol e m n et}
    (h : lowerIrTypeStep lib fOol fOol e = some et) :
    lowerIrTypeStep lib fIn fOol (.vector e m n) = some (.vector et m n) := by
  simp only [lowerIrTypeStep, h]

private theorem _irc_step_array {lib fIn fOol e c et}
    (hc : (c == 0) = false)
    (h : lowerIrTypeStep lib fIn fOol e = some et) :
    lowerIrTypeStep lib fIn fOol (.array e c) = some (.array et c) := by
  simp only [lowerIrTypeStep, hc, Bool.false_eq_true, ↓reduceIte, h]

private theorem _irc_step_endpoint_local {lib fIn fOol role protoName nullable transport p}
    (hp : lib.protocols.find? (fun x => x.name == protoName) = some p)
    (hok : ((role == "client" || role == "server") && transport == "Channel" &&
      (p.protocolTransport == "Channel")) = true) :
    lowerIrTypeStep lib fIn fOol (.endpoint role protoName nullable transport) =
      some (.handle (channelHandleSpec nullable)) := by
  simp only [lowerIrTypeStep, IrLibraryDecl.findProtocol, hp, hok, ↓reduceIte]

private theorem _irc_step_endpoint_ext {lib fIn fOol role protoName nullable transport}
    (hp : lib.protocols.find? (fun x => x.name == protoName) = none)
    (hok : ((role == "client" || role == "server") && transport == "Channel") = true) :
    lowerIrTypeStep lib fIn fOol (.endpoint role protoName nullable transport) =
      some (.handle (channelHandleSpec nullable)) := by
  simp only [lowerIrTypeStep, IrLibraryDecl.findProtocol, hp, hok, Bool.and_true, ↓reduceIte]

private theorem _irc_lower_type_of {lib irTy ty k}
    (hk : lib.compositeDeclBound = k)
    (h : lowerIrTypeStep lib (lowerIrIdent lib [] [] k) (lowerIrIdent lib [] [] k) irTy = some ty) :
    lowerIrType lib irTy = some ty := by
  simp only [lowerIrType, hk, h]

private theorem _irc_lower_named_of {lib name ty k}
    (hk : lib.compositeDeclBound = k + 1)
    (h : lowerIrIdent lib [] [] (k + 1) name false = some ty) :
    FidlNamedTypeMatchesIr lib name ty := by
  simp only [FidlNamedTypeMatchesIr, lowerIrNamedType, lowerIrType, lowerIrTypeStep, hk, h]

private theorem _irc_lower_opt_of {lib name ty k}
    (hk : lib.compositeDeclBound = k + 1)
    (h : lowerIrIdent lib [] [] (k + 1) name true = some ty) :
    lowerIrType lib (.identifier name true) = some ty := by
  simp only [lowerIrType, lowerIrTypeStep, hk, h]

private theorem _irc_step_struct {lib v inl k name nullable s fs}
    (hl : lib.lookupDecl name = some (.struct s))
    (hvis : v.contains name = false)
    (hmem : _irc_MapOk (fun m : IrStructMember =>
      (lowerIrTypeStep lib
          (lowerIrIdent lib (name :: v) (if nullable then [name] else name :: inl) k)
          (lowerIrIdent lib (name :: v) [] k) m.ty).map
        (fun mty => { name := m.name, ty := mty, offset := m.offset : FidlField })) s.members fs)
    (hok : structOffsetsValid s.size 0 1 fs = true)
    (hdist : stringsDistinct (fs.map (fun f => f.name)) = true) :
    lowerIrIdent lib v inl (k + 1) name nullable =
      some (if nullable then .box (.struct s.size fs s.isResource) else .struct s.size fs s.isResource) := by
  simp only [lowerIrIdent, hl, hvis, Bool.false_eq_true, ↓reduceIte]
  rw [_irc_MapOk.to_mapOpt_eq (fun m => by cases lowerIrTypeStep lib _ _ m.ty <;> rfl) hmem]
  simp only [hok, hdist, Bool.not_true, Bool.or_self, Bool.false_eq_true, ↓reduceIte]

private theorem _irc_step_table {lib v inl k name tb fs}
    (hl : lib.lookupDecl name = some (.table tb))
    (hvis : v.contains name = false)
    (hmem : _irc_MapOk (fun m : IrTableMember =>
      (lowerIrTypeStep lib
          (lowerIrIdent lib (name :: v) [] k)
          (lowerIrIdent lib (name :: v) [] k) m.ty).map
        (fun mty => { ordinal := m.ordinal, name := m.name, ty := mty : FidlTableField })) tb.members fs)
    (hord : tableOrdinalsValid 0 fs = true)
    (hdist : stringsDistinct (fs.map (fun f => f.name)) = true) :
    lowerIrIdent lib v inl (k + 1) name false = some (.table fs tb.isResource) := by
  simp only [lowerIrIdent, hl, hvis, Bool.false_eq_true, ↓reduceIte]
  rw [_irc_MapOk.to_mapOpt_eq (fun m => by cases lowerIrTypeStep lib _ _ m.ty <;> rfl) hmem]
  simp only [hord, hdist, Bool.not_true, Bool.or_self, Bool.false_eq_true, ↓reduceIte]

private theorem _irc_step_union {lib v inl k name nullable u vs}
    (hl : lib.lookupDecl name = some (.union u))
    (hvis : v.contains name = false)
    (hmem : _irc_MapOk (fun m : IrUnionMember =>
      (lowerIrTypeStep lib
          (lowerIrIdent lib (name :: v) [] k)
          (lowerIrIdent lib (name :: v) [] k) m.ty).map
        (fun mty => { ordinal := m.ordinal, name := m.name, ty := mty : FidlUnionVariant })) u.members vs)
    (hord : unionOrdinalsValid 0#64 vs = true)
    (hdist : stringsDistinct (vs.map (fun f => f.name)) = true) :
    lowerIrIdent lib v inl (k + 1) name nullable = some (.union vs (!u.strict) nullable u.isResource) := by
  simp only [lowerIrIdent, hl, hvis, Bool.false_eq_true, ↓reduceIte]
  rw [_irc_MapOk.to_mapOpt_eq (fun m => by cases lowerIrTypeStep lib _ _ m.ty <;> rfl) hmem]
  simp only [hord, hdist, Bool.not_true, Bool.or_self, Bool.false_eq_true, ↓reduceIte]

private theorem _irc_step_struct_rec_box {lib v inl k name s}
    (hl : lib.lookupDecl name = some (.struct s))
    (hvis : v.contains name = true) :
    lowerIrIdent lib v inl (k + 1) name true = some (.box (.ref name s.size 8)) := by
  simp only [lowerIrIdent, hl, hvis, ↓reduceIte, Bool.not_true, Bool.false_and, Bool.false_eq_true]

private theorem _irc_step_struct_rec_nonnull {lib v inl k name s}
    (hl : lib.lookupDecl name = some (.struct s))
    (hvis : v.contains name = true)
    (hinl : inl.contains name = false) :
    lowerIrIdent lib v inl (k + 1) name false = some (.ref name s.size 8) := by
  simp only [lowerIrIdent, hl, hvis, hinl, ↓reduceIte, Bool.not_false, Bool.true_and,
    Bool.false_eq_true]

private theorem _irc_step_table_rec {lib v inl k name tb}
    (hl : lib.lookupDecl name = some (.table tb))
    (hvis : v.contains name = true) :
    lowerIrIdent lib v inl (k + 1) name false = some (.ref name 16 8) := by
  simp only [lowerIrIdent, hl, hvis, ↓reduceIte, Bool.false_eq_true]

private theorem _irc_step_union_rec {lib v inl k name nullable u}
    (hl : lib.lookupDecl name = some (.union u))
    (hvis : v.contains name = true) :
    lowerIrIdent lib v inl (k + 1) name nullable =
      some (.ref (if nullable then name ++ ":optional" else name) 16 8) := by
  simp only [lowerIrIdent, hl, hvis, ↓reduceIte]

private theorem _irc_step_enum {lib v inl k name en res}
    (hl : lib.lookupDecl name = some (.enum en))
    (hok : (let p := lowerIrPrim en.subtype
      let limit := 2 ^ (8 * p.inlineSize)
      if p == .bool || p == .float32 || p == .float64 ||
          !en.members.all (fun m => m.2 < limit) ||
          !stringsDistinct (en.members.map (fun m => m.1)) then none
      else if en.strict then some (.strictEnum p (sortDedupNat (en.members.map (fun m => m.2))))
      else some (.prim p)) = some res) :
    lowerIrIdent lib v inl (k + 1) name false = some res := by
  simp only [lowerIrIdent, hl, Bool.false_eq_true, ↓reduceIte]; exact hok

private theorem _irc_step_bits {lib v inl k name b res}
    (hl : lib.lookupDecl name = some (.bits b))
    (hok : (let p := lowerIrPrim b.subtype
      let limit := 2 ^ (8 * p.inlineSize)
      let isUnsigned := p == .uint8 || p == .uint16 || p == .uint32 || p == .uint64
      if !isUnsigned || b.mask ≥ limit ||
          !b.members.all (fun m => m.2 < limit && (m.2 &&& b.mask) == m.2) ||
          !stringsDistinct (b.members.map (fun m => m.1)) then none
      else if b.strict then some (.strictBits p b.mask)
      else some (.prim p)) = some res) :
    lowerIrIdent lib v inl (k + 1) name false = some res := by
  simp only [lowerIrIdent, hl, Bool.false_eq_true, ↓reduceIte]; exact hok

private theorem _irc_step_protocol {lib v inl k name nullable p}
    (hl : lib.lookupDecl name = some (.protocol p))
    (htr : (p.protocolTransport == "Channel") = true) :
    lowerIrIdent lib v inl (k + 1) name nullable = some (.handle (channelHandleSpec nullable)) := by
  simp only [lowerIrIdent, hl, htr, ↓reduceIte]

private theorem _irc_step_ext_protocol {lib v inl k name nullable}
    (hl : lib.lookupDecl name = some .externalProtocol) :
    lowerIrIdent lib v inl (k + 1) name nullable = some (.handle (channelHandleSpec nullable)) := by
  simp only [lowerIrIdent, hl]

private theorem _irc_step_payload_none {lib} : lowerIrPayload lib none = some none := rfl

private theorem _irc_step_payload_some {lib t ty} (h : lowerIrType lib t = some ty) :
    lowerIrPayload lib (some t) = some (some ty) := by
  simp only [lowerIrPayload, h]

private theorem _irc_step_method_oneWay {lib m req}
    (hord : (m.ordinal == 0#64) = false)
    (hhr : m.hasRequest = true) (hhs : m.hasResponse = false) (hrsp : m.responsePayload = none)
    (hreq : lowerIrPayload lib m.requestPayload = some req) :
    lowerIrMethod lib m =
      some { name := m.name, ordinal := m.ordinal, strict := m.strict, kind := .oneWay req } := by
  simp only [lowerIrMethod, hord, hhr, hhs, hrsp, hreq, Bool.false_eq_true, ↓reduceIte]

private theorem _irc_step_method_twoWay {lib m req resp}
    (hord : (m.ordinal == 0#64) = false)
    (hhr : m.hasRequest = true) (hhs : m.hasResponse = true)
    (hreq : lowerIrPayload lib m.requestPayload = some req)
    (hrsp : lowerIrPayload lib m.responsePayload = some resp) :
    lowerIrMethod lib m =
      some { name := m.name, ordinal := m.ordinal, strict := m.strict, kind := .twoWay req resp } := by
  simp only [lowerIrMethod, hord, hhr, hhs, hreq, hrsp, Bool.false_eq_true, ↓reduceIte]

private theorem _irc_step_method_event {lib m resp}
    (hord : (m.ordinal == 0#64) = false)
    (hhr : m.hasRequest = false) (hhs : m.hasResponse = true) (hreq : m.requestPayload = none)
    (hrsp : lowerIrPayload lib m.responsePayload = some resp) :
    lowerIrMethod lib m =
      some { name := m.name, ordinal := m.ordinal, strict := m.strict, kind := .event resp } := by
  simp only [lowerIrMethod, hord, hhr, hhs, hreq, hrsp, Bool.false_eq_true, ↓reduceIte]

private theorem _irc_step_protocol_decl {lib p ms}
    (hok : (p.protocolTransport == "Channel" &&
      methodOrdinalsDistinct (p.methods.map (fun m => m.ordinal)) &&
      stringsDistinct (p.methods.map (fun m => m.name))) = true)
    (hms : _irc_MapOk (lowerIrMethod lib) p.methods ms) :
    FidlProtocolMatchesIr lib p { name := p.name, methods := ms, openness := p.openness } := by
  have h1 : p.protocolTransport == "Channel" := by
    cases h : (p.protocolTransport == "Channel") <;> simp [h] at hok ⊢
  have h2 : methodOrdinalsDistinct (p.methods.map (fun m => m.ordinal)) := by
    cases h : methodOrdinalsDistinct (p.methods.map (fun m => m.ordinal)) <;> simp [h] at hok ⊢
  have h3 : stringsDistinct (p.methods.map (fun m => m.name)) := by
    cases h : stringsDistinct (p.methods.map (fun m => m.name)) <;> simp [h] at hok ⊢
  simp only [FidlProtocolMatchesIr, lowerIrProtocol, bne, h1, h2, h3,
    Bool.not_true, Bool.or_self, Bool.false_eq_true, ↓reduceIte, hms.to_mapOpt]

private theorem _irc_protos_cons {lib p fp ps fps}
    (h1 : FidlProtocolMatchesIr lib p fp)
    (h2 : mapOpt (lowerIrProtocol lib) ps = some fps) :
    mapOpt (lowerIrProtocol lib) (p :: ps) = some (fp :: fps) := by
  simp only [FidlProtocolMatchesIr] at h1
  simp only [mapOpt, h1, h2]

private theorem _irc_named_types_cons {lib n ty ns ts}
    (h1 : FidlNamedTypeMatchesIr lib n ty)
    (h2 : mapOpt (fun x => match lowerIrNamedType lib x with
      | some t => some (x, t) | none => none) ns = some ts) :
    mapOpt (fun x => match lowerIrNamedType lib x with
      | some t => some (x, t) | none => none) (n :: ns) = some ((n, ty) :: ts) := by
  simp only [FidlNamedTypeMatchesIr] at h1
  simp only [mapOpt, h1, h2]

private theorem _irc_lower_named_types_of {lib ns ts}
    (hns : lib.structs.map (fun s => s.name) ++ lib.tables.map (fun t => t.name) ++
      lib.unions.map (fun u => u.name) = ns)
    (h : mapOpt (fun n => match lowerIrNamedType lib n with
      | some ty => some (n, ty) | none => none) ns = some ts) :
    lowerIrNamedTypes lib = some ts := by
  simp only [lowerIrNamedTypes, hns]
  exact (_irc_mapOpt_congr (fun n => by cases lowerIrNamedType lib n <;> rfl)).trans h

private theorem _irc_contains_nil (x : String) : ([] : List String).contains x = false := rfl

private theorem _irc_contains_cons_hit (x : String) (xs : List String) :
    (x :: xs).contains x = true := by
  simp only [List.contains_cons, beq_self_eq_true, Bool.true_or]

private theorem _irc_contains_cons_miss {a x : String} {xs : List String}
    (hne : (x == a) = false) (h : xs.contains x = false) :
    (a :: xs).contains x = false := by
  simp only [List.contains_cons, hne, h, Bool.false_or]

private theorem _irc_contains_cons_tail {a x : String} {xs : List String}
    (h : xs.contains x = true) : (a :: xs).contains x = true := by
  simp only [List.contains_cons, h, Bool.or_true]

private theorem _irc_find_append_left {p : α → Bool} {l r : List α} {v : α}
    (h : l.find? p = some v) : (l ++ r).find? p = some v := by
  simp only [List.find?_append, h, Option.some_or]

private theorem _irc_find_append_right {p : α → Bool} {l r : List α} {res : Option α}
    (hl : l.find? p = none) (hr : r.find? p = res) : (l ++ r).find? p = res := by
  simp only [List.find?_append, hl, Option.none_or, hr]

private theorem _irc_typeEnvEntry_opt {lib rname u ty}
    (hu : (lib.unions ++ lib.depUnions).find? (fun x => x.name ++ ":optional" == rname) = some u)
    (ht : lowerIrType lib (.identifier u.name true) = some ty) :
    lowerIrTypeEnvEntry lib rname = some ty := by
  simp only [lowerIrTypeEnvEntry, hu, ht]

private theorem _irc_typeEnvEntry_named {lib rname ty}
    (hu : (lib.unions ++ lib.depUnions).find? (fun x => x.name ++ ":optional" == rname) = none)
    (ht : lowerIrNamedType lib rname = some ty) :
    lowerIrTypeEnvEntry lib rname = some ty := by
  simp only [lowerIrTypeEnvEntry, hu, ht]

private theorem _irc_typeEnvAux_nil {lib k acc} :
    lowerIrTypeEnvAux lib k [] acc = some acc := by
  cases k <;> rfl

private theorem _irc_typeEnvAux_cons {lib k r rs acc rsClean ty fresh rest}
    (hclean : rs.filter (fun x => x != r && !acc.any (fun e => e.1 == x)) = rsClean)
    (hnot : acc.any (fun e => e.1 == r) = false)
    (he : lowerIrTypeEnvEntry lib r = some ty)
    (hfresh : (dedupStrings (collectFidlRefNames ty)).filter
      (fun m => m != r && !rsClean.contains m && !acc.any (fun e => e.1 == m)) = fresh)
    (hrest : lowerIrTypeEnvAux lib k (rsClean ++ fresh) (acc ++ [(r, ty)]) = some rest) :
    lowerIrTypeEnvAux lib (k + 1) (r :: rs) acc = some rest := by
  simp only [lowerIrTypeEnvAux, hclean, hnot, Bool.false_eq_true, ↓reduceIte, he, hfresh, hrest]

private theorem _irc_typeEnv_empty {lib protos types}
    (hinit : dedupStrings ((types.map (fun p => p.2) ++
      protos.flatMap (fun p => p.methods.flatMap (fun m =>
        m.requestType.toList ++ m.responseType.toList))).flatMap collectFidlRefNames) = []) :
    lowerIrTypeEnv lib protos types = some [] := by
  simp only [lowerIrTypeEnv, hinit, List.isEmpty_nil, ↓reduceIte]

private theorem _irc_typeEnv_of {lib protos types initRefs k2 te}
    (hinit : dedupStrings ((types.map (fun p => p.2) ++
      protos.flatMap (fun p => p.methods.flatMap (fun m =>
        m.requestType.toList ++ m.responseType.toList))).flatMap collectFidlRefNames) = initRefs)
    (hne : initRefs.isEmpty = false)
    (h2k : 2 * lib.compositeDeclBound = k2)
    (haux : lowerIrTypeEnvAux lib k2 initRefs [] = some te) :
    lowerIrTypeEnv lib protos types = some te := by
  simp only [lowerIrTypeEnv, hinit, hne, h2k, Bool.false_eq_true, ↓reduceIte, haux]
"###

end FidlgenCurry.EmitIrConformance
