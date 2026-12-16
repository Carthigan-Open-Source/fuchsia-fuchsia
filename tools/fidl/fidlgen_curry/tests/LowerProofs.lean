/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Well-formedness, determinism, and translation-validation properties of
`FidlgenCurry.Lower` (`lowerIrToSchema`, `validateLayoutHints`, `structLayout`,
`parseEnumRaw`, `parseBitsRaw`, and `enumMemberRawVals`).

Covers pointwise `mapE` characterization, primitive/type/method/protocol/library
lowering invariants, struct layout alignment bounds, and concrete kernel-checked
acceptance and fail-closed rejection theorems for struct field offsets,
`hasPadding`, struct `inlineSize` (trailing alignment padding), and enum/bits
integer literal range bounds.

Pure-kernel proofs only (zero `sorry`, zero `bv_decide`, zero
`native_decide`); audited by `:lower_proofs_test`.
-/
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import sdk.vx.tcb.fidl.Schema

namespace FidlgenCurry.LowerProofs

open FidlgenCurry.Ir
open FidlgenCurry.Lower
open Sdk.Vx.Tcb.Fidl.Schema

/-! ### Pointwise Relations -/

/-- Two lists related element-wise by `R` (a self-contained `Pointwise`). -/
inductive Pointwise {α β : Type} (R : α → β → Prop) : List α → List β → Prop
  | nil : Pointwise R [] []
  | cons {a : α} {b : β} {as : List α} {bs : List β} :
      R a b → Pointwise R as bs → Pointwise R (a :: as) (b :: bs)

/-- Pointwise-related lists have equal length. -/
theorem Pointwise.length_eq {α β : Type} {R : α → β → Prop} :
    ∀ {xs : List α} {ys : List β}, Pointwise R xs ys → xs.length = ys.length
  | _, _, .nil => rfl
  | _, _, .cons _ h => by simp [Pointwise.length_eq h]

/-- Every element of the right list is related to some element of the left list. -/
theorem Pointwise.exists_of_mem_right {α β : Type} {R : α → β → Prop} :
    ∀ {xs : List α} {ys : List β}, Pointwise R xs ys → ∀ {b : β}, b ∈ ys → ∃ a ∈ xs, R a b
  | _, _, .nil, _, hb => by cases hb
  | _, _, .cons hab h, _, hb => by
    cases hb with
    | head => exact ⟨_, List.mem_cons_self, hab⟩
    | tail _ hb' =>
      obtain ⟨a, ha, hr⟩ := Pointwise.exists_of_mem_right h hb'
      exact ⟨a, List.mem_cons_of_mem _ ha, hr⟩

/-! ### `mapE` -/

/-- `mapE` succeeds exactly when `f` succeeds pointwise, relating inputs and outputs. -/
theorem mapE_ok_iff {α β : Type} (f : α → Except String β) :
    ∀ (xs : List α) (ys : List β),
      mapE f xs = .ok ys ↔ Pointwise (fun a b => f a = .ok b) xs ys
  | [], ys => by
    cases ys with
    | nil => exact ⟨fun _ => .nil, fun _ => rfl⟩
    | cons y ys =>
      constructor
      · intro h; cases h
      · intro h; cases h
  | x :: xs, ys => by
    unfold mapE
    cases hf : f x with
    | error e =>
      simp only
      constructor
      · intro h; cases h
      · intro h
        cases h with
        | cons hx _ => rw [hf] at hx; cases hx
    | ok b =>
      cases hr : mapE f xs with
      | error e =>
        simp only
        constructor
        · intro h; cases h
        · intro h
          cases h with
          | cons _ hxs =>
            have := (mapE_ok_iff f xs _).mpr hxs
            rw [hr] at this; cases this
      | ok bs =>
        simp only [Except.ok.injEq]
        constructor
        · intro h
          subst h
          exact Pointwise.cons hf ((mapE_ok_iff f xs bs).mp hr)
        · intro h
          cases h with
          | cons hx hxs =>
            rw [hf] at hx
            cases hx
            have h2 := (mapE_ok_iff f xs _).mpr hxs
            rw [hr] at h2
            cases h2
            rfl

/-- `mapE` preserves length. -/
theorem mapE_length {α β : Type} {f : α → Except String β} {xs : List α} {ys : List β}
    (h : mapE f xs = .ok ys) : ys.length = xs.length :=
  ((mapE_ok_iff f xs ys).mp h).length_eq.symm

/-- `mapE` of the empty list. -/
theorem mapE_nil {α β : Type} (f : α → Except String β) : mapE f [] = .ok [] := rfl

/-! ### Primitive Lowering -/

/-- Every successfully lowered primitive has exactly the FIDL v2 inline size that the
    translation validator (`primSize`) independently assigns to its IR subtype. -/
theorem lowerPrim_inlineSize {s : String} {p : FidlPrimType} (h : lowerPrim s = .ok p) :
    primSize s = some p.inlineSize := by
  unfold lowerPrim at h
  split at h <;> (try cases h) <;> rfl

/-- Lowering of the canonical scalar subtypes. -/
theorem lowerPrim_bool : lowerPrim "bool" = .ok .bool := rfl
theorem lowerPrim_uint32 : lowerPrim "uint32" = .ok .uint32 := rfl
theorem lowerPrim_uint64 : lowerPrim "uint64" = .ok .uint64 := rfl

/-- Floating-point types lower to distinct IEEE-754 `FidlPrimType` descriptors. -/
theorem lowerPrim_float64 : lowerPrim "float64" = .ok .float64 := rfl

/-! ### Strict Enum Member Canonicalization (RFC-0033) -/

/-- `insertSortedNat` adds exactly `x` to the member set. -/
theorem insertSortedNat_mem (x y : Nat) :
    ∀ (ys : List Nat), y ∈ insertSortedNat x ys ↔ y = x ∨ y ∈ ys
  | [] => by simp [insertSortedNat]
  | z :: zs => by
    unfold insertSortedNat
    by_cases hlt : x < z
    · simp [hlt]
    · by_cases heq : x = z
      · subst heq; simp
      · have hbeq : (x == z) = false := by simpa using heq
        simp only [hlt, ↓reduceIte, hbeq, Bool.false_eq_true, List.mem_cons,
          insertSortedNat_mem x y zs]
        exact or_left_comm

/-- `insertSortedNat` preserves strictly ascending order. -/
theorem insertSortedNat_pairwise (x : Nat) :
    ∀ {ys : List Nat}, ys.Pairwise (· < ·) → (insertSortedNat x ys).Pairwise (· < ·)
  | [], _ => by simp [insertSortedNat]
  | z :: zs, h => by
    obtain ⟨hz, hzs⟩ := List.pairwise_cons.mp h
    unfold insertSortedNat
    by_cases hlt : x < z
    · simp only [hlt, ↓reduceIte]
      refine List.pairwise_cons.mpr ⟨?_, h⟩
      intro w hw
      cases List.mem_cons.mp hw with
      | inl hw => omega
      | inr hw => have := hz w hw; omega
    · by_cases heq : x = z
      · subst heq; simpa using h
      · have hbeq : (x == z) = false := by simpa using heq
        simp only [hlt, ↓reduceIte, hbeq, Bool.false_eq_true]
        refine List.pairwise_cons.mpr ⟨?_, insertSortedNat_pairwise x hzs⟩
        intro w hw
        cases (insertSortedNat_mem x w zs).mp hw with
        | inl hw => omega
        | inr hw => exact hz w hw

/-- Canonical strict-enum member lists contain exactly the parsed member values. -/
theorem sortDedupNat_mem (y : Nat) : ∀ (xs : List Nat), y ∈ sortDedupNat xs ↔ y ∈ xs
  | [] => by simp [sortDedupNat]
  | x :: xs => by
    have ih := sortDedupNat_mem y xs
    simp only [sortDedupNat, List.foldr_cons] at ih ⊢
    rw [insertSortedNat_mem, ih, List.mem_cons]

/-- Canonical strict-enum member lists are strictly ascending (hence duplicate-free), so
    strict enums with the same member set lower to identical `FidlType`s. -/
theorem sortDedupNat_pairwise : ∀ (xs : List Nat), (sortDedupNat xs).Pairwise (· < ·)
  | [] => by simp [sortDedupNat]
  | x :: xs => by
    have ih := sortDedupNat_pairwise xs
    simp only [sortDedupNat, List.foldr_cons] at ih ⊢
    exact insertSortedNat_pairwise x ih

private theorem half_lt_modulus {p : FidlPrimType} (hs : isSignedIntPrim p = true) :
    2 ^ (8 * p.inlineSize - 1) < 2 ^ (8 * p.inlineSize) := by
  cases p <;> simp [isSignedIntPrim, FidlPrimType.inlineSize] at hs ⊢

/-- Every parsed enum member value is an in-range raw bit pattern of the underlying integer primitive. -/
theorem parseEnumRaw_lt {p : FidlPrimType} {s : String} {r : Nat} (h : parseEnumRaw p s = .ok r) :
    r < 2 ^ (8 * p.inlineSize) := by
  unfold parseEnumRaw at h
  dsimp only at h
  cases hu : isUnsignedIntPrim p with
  | true =>
    simp only [hu, ↓reduceIte] at h
    cases hs : isNegDecimal s with
    | true => simp [hs] at h
    | false =>
      simp only [hs, Bool.false_eq_true, ↓reduceIte] at h
      cases hn : parseDecimalNat? s with
      | none => simp [hn] at h
      | some n =>
        simp only [hn] at h
        split at h
        · injection h with hr; omega
        · cases h
  | false =>
    simp only [hu, Bool.false_eq_true, ↓reduceIte] at h
    cases hsig : isSignedIntPrim p with
    | false => simp [hsig] at h
    | true =>
      have hhalf := half_lt_modulus hsig
      simp only [hsig, ↓reduceIte] at h
      cases hs : isNegDecimal s with
      | true =>
        simp only [hs, ↓reduceIte] at h
        cases hm : parseNegMagnitude? s with
        | none => simp [hm] at h
        | some mag =>
          simp only [hm] at h
          split at h
          · rename_i hmag
            simp only [Bool.and_eq_true, decide_eq_true_eq] at hmag
            injection h with hr
            omega
          · cases h
      | false =>
        simp only [hs, Bool.false_eq_true, ↓reduceIte] at h
        cases hn : parseDecimalNat? s with
        | none => simp [hn] at h
        | some n =>
          simp only [hn] at h
          split at h
          · injection h with hr; omega
          · cases h

/-- Every parsed bits member value is an in-range unsigned bit pattern of the underlying primitive. -/
theorem parseBitsRaw_lt {p : FidlPrimType} {s : String} {r : Nat} (h : parseBitsRaw p s = .ok r) :
    r < 2 ^ (8 * p.inlineSize) := by
  unfold parseBitsRaw at h
  dsimp only at h
  cases hu : isUnsignedIntPrim p with
  | false => simp [hu] at h
  | true =>
    simp only [hu, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at h
    cases hs : isNegDecimal s with
    | true => simp [hs] at h
    | false =>
      simp only [hs, Bool.false_eq_true, ↓reduceIte] at h
      cases hn : parseDecimalNat? s with
      | none => simp [hn] at h
      | some n =>
        simp only [hn] at h
        split at h
        · injection h with hr; omega
        · cases h

/-- Every canonical strict-enum member value is a raw bit pattern of the underlying primitive. -/
theorem enumMemberRawVals_lt {p : FidlPrimType} {ms : List IrEnumMember} {rs : List Nat}
    (h : enumMemberRawVals p ms = .ok rs) : ∀ r ∈ rs, r < 2 ^ (8 * p.inlineSize) := by
  unfold enumMemberRawVals at h
  split at h
  · cases h
  · split at h
    · cases h
    · split at h
      · rename_i vs hvs
        cases h
        intro r hr
        have hpw := (mapE_ok_iff _ _ _).mp hvs
        obtain ⟨m, _, hm⟩ := hpw.exists_of_mem_right ((sortDedupNat_mem r vs).mp hr)
        exact parseEnumRaw_lt hm
      · cases h

/-! ### Type Lowering -/

/-- Zero fuel always fails (recursive types are rejected rather than looping). -/
theorem lowerType_zero (lib : IrLibrary) (t : IrType) :
    ∃ e, lowerType lib 0 t = .error e := ⟨_, rfl⟩

/-- Strings lower to schema strings with identical bound and nullability. -/
theorem lowerType_string (lib : IrLibrary) (fuel : Nat) (m : Option Nat) (n : Bool)
    (sh : IrTypeShapeV2) :
    lowerType lib (fuel + 1) (.string m n sh) = .ok (.string m n) := rfl

/-- Handles with 32-bit `objType` and `rights` lower to schema handles with identical object type,
    rights, and nullability (while out-of-range values fail closed). -/
theorem lowerType_handle (lib : IrLibrary) (fuel : Nat) (sub : String) (ot r : Nat) (n : Bool)
    (sh : IrTypeShapeV2) (hot : ot < 2 ^ 32) (hr : r < 2 ^ 32) :
    lowerType lib (fuel + 1) (.handle sub ot r n sh) =
      .ok (.handle { objType := BitVec.ofNat 32 ot, rights := BitVec.ofNat 32 r, nullable := n }) := by
  unfold lowerType lowerTypeAux
  have hcond : (ot ≥ 2 ^ 32 || r ≥ 2 ^ 32) = false := by
    simp only [Bool.or_eq_false_iff, decide_eq_false_iff_not]
    omega
  simp [hcond]

/-- Channel endpoints (`role` in `{"client", "server"}`, `endpointTransport = "Channel"`)
    lower to non-wildcard channel handles with default channel rights. -/
theorem lowerType_endpoint (lib : IrLibrary) (fuel : Nat) (role proto : String) (n : Bool)
    (sh : IrTypeShapeV2)
    (hrole : role = "client" ∨ role = "server")
    (htr : lib.endpointTransport proto = "Channel") :
    lowerType lib (fuel + 1) (.endpoint role proto n sh) =
      .ok (.handle { objType := ZX_OBJ_TYPE_CHANNEL, rights := ZX_DEFAULT_CHANNEL_RIGHTS, nullable := n }) := by
  unfold lowerType lowerTypeAux channelSpec
  rcases hrole with rfl | rfl <;> simp [htr]

/-- Vectors lower element-wise, preserving bound and nullability. -/
theorem lowerType_vector {lib : IrLibrary} {fuel : Nat} {e : IrType} {m : Option Nat} {n : Bool}
    {sh : IrTypeShapeV2} {t : FidlType} (h : lowerType lib (fuel + 1) (.vector e m n sh) = .ok t) :
    ∃ e', lowerType lib fuel e = .ok e' ∧ t = .vector e' m n := by
  simp only [lowerType, lowerTypeAux] at h ⊢
  cases he : lowerTypeAux lib [] [] fuel e with
  | error err => rw [he] at h; cases h
  | ok e' =>
    rw [he] at h
    cases h
    exact ⟨e', rfl, rfl⟩

/-- Arrays lower element-wise with positive count, rejecting `count = 0`. -/
theorem lowerType_array {lib : IrLibrary} {fuel : Nat} {e : IrType} {c : Nat}
    {sh : IrTypeShapeV2} {t : FidlType} (h : lowerType lib (fuel + 1) (.array e c sh) = .ok t) :
    0 < c ∧ ∃ e', lowerType lib fuel e = .ok e' ∧ t = .array e' c := by
  simp only [lowerType, lowerTypeAux] at h ⊢
  split at h
  · cases h
  · rename_i hc
    have hpos : 0 < c := by simp only [beq_iff_eq] at hc; omega
    cases he : lowerTypeAux lib [] [] fuel e with
    | error err => rw [he] at h; cases h
    | ok e' =>
      rw [he] at h
      cases h
      exact ⟨hpos, e', rfl, rfl⟩

/-! ### Method & Protocol Lowering -/

/-- A successfully lowered method preserves the IR name, strictness, and direction flags,
    carries the exact 64-bit IR ordinal, and that ordinal is non-zero (so transactional header
    validation never rejects it as `invalidOrdinal`). -/
theorem lowerMethod_spec {lib : IrLibrary} {m : IrMethod} {fm : FidlMethod}
    (h : lowerMethod lib m = .ok fm) :
    fm.name = m.name ∧ fm.strict = m.strict ∧
    fm.hasRequest = m.hasRequest ∧ fm.hasResponse = m.hasResponse ∧
    fm.ordinal.toNat = m.ordinal ∧ fm.ordinal ≠ 0#64 ∧
    (fm.hasRequest = true ∨ fm.hasResponse = true) := by
  unfold lowerMethod at h
  split at h
  · cases h
  · rename_i hord
    simp only [Bool.or_eq_true, beq_iff_eq, decide_eq_true_eq, not_or, Nat.not_le] at hord
    have htoNat : (BitVec.ofNat 64 m.ordinal).toNat = m.ordinal := by
      rw [BitVec.toNat_ofNat]; exact Nat.mod_eq_of_lt hord.2
    have hnz : BitVec.ofNat 64 m.ordinal ≠ 0#64 := by
      intro h0
      have := congrArg BitVec.toNat h0
      rw [htoNat] at this
      exact hord.1 this
    cases hreq : m.hasRequest <;> cases hresp : m.hasResponse
    · simp [hreq, hresp] at h
    · simp only [hreq, hresp] at h
      cases hrp : m.requestPayload with
      | some _ => simp [hrp] at h
      | none =>
        simp only [hrp] at h
        cases hr : lowerPayload lib m.responsePayload with
        | error _ => simp [hr] at h
        | ok resp =>
          rw [hr] at h
          cases h
          exact ⟨rfl, rfl, rfl, rfl, htoNat, hnz, Or.inr rfl⟩
    · simp only [hreq, hresp] at h
      cases hrp : m.responsePayload with
      | some _ => simp [hrp] at h
      | none =>
        simp only [hrp] at h
        cases hq : lowerPayload lib m.requestPayload with
        | error _ => simp [hq] at h
        | ok req =>
          rw [hq] at h
          cases h
          exact ⟨rfl, rfl, rfl, rfl, htoNat, hnz, Or.inl rfl⟩
    · simp only [hreq, hresp] at h
      cases hq : lowerPayload lib m.requestPayload with
      | error _ => simp [hq] at h
      | ok req =>
        cases hr : lowerPayload lib m.responsePayload with
        | error _ => simp [hq, hr] at h
        | ok resp =>
          rw [hq, hr] at h
          cases h
          exact ⟨rfl, rfl, rfl, rfl, htoNat, hnz, Or.inl rfl⟩

/-- Lowered protocols keep their name, validated openness, and exactly one lowered method per IR method. -/
theorem lowerProtocol_spec {lib : IrLibrary} {p : IrProtocol} {fp : FidlProtocol}
    (h : lowerProtocol lib p = .ok fp) :
    fp.name = p.name ∧
    lowerOpenness p.openness = .ok fp.openness ∧
    Pointwise (fun m fm => lowerMethod lib m = .ok fm) p.methods fp.methods := by
  unfold lowerProtocol at h
  split at h
  · cases h
  · split at h
    · cases h
    · split at h
      · cases h
      · cases hop : lowerOpenness p.openness with
        | error e => rw [hop] at h; cases h
        | ok opn =>
          rw [hop] at h
          cases hm : mapE (lowerMethod lib) p.methods with
          | error e => rw [hm] at h; cases h
          | ok ms =>
            rw [hm] at h
            cases h
            exact ⟨rfl, rfl, (mapE_ok_iff _ _ _).mp hm⟩

/-- Lowered protocols have exactly as many methods as their IR declaration. -/
theorem lowerProtocol_length {lib : IrLibrary} {p : IrProtocol} {fp : FidlProtocol}
    (h : lowerProtocol lib p = .ok fp) : fp.methods.length = p.methods.length :=
  (lowerProtocol_spec h).2.2.length_eq.symm

/-! ### Library Lowering -/

/-- `lowerIrToSchema` lowers every IR protocol, in order, and emits exactly one named type
    per IR struct, table, and union declaration (in that order, keyed by qualified name). -/
theorem lowerIrToSchema_spec {lib : IrLibrary} {protos : List FidlProtocol}
    {types : List (String × FidlType)} (h : lowerIrToSchema lib = .ok (protos, types)) :
    Pointwise (fun p fp => lowerProtocol lib p = .ok fp) lib.protocols protos ∧
    types.map (·.1) = lib.structs.map (·.name) ++ lib.tables.map (·.name) ++ lib.unions.map (·.name) := by
  unfold lowerIrToSchema at h
  cases hp : mapE (lowerProtocol lib) lib.protocols with
  | error e => rw [hp] at h; cases h
  | ok ps =>
    rw [hp] at h
    cases ht : lowerNamedTypes lib with
    | error e => rw [ht] at h; cases h
    | ok ts =>
      rw [ht] at h
      cases h
      refine ⟨(mapE_ok_iff _ _ _).mp hp, ?_⟩
      unfold lowerNamedTypes at ht
      have hf := (mapE_ok_iff _ _ _).mp ht
      clear ht hp
      generalize lib.structs.map (·.name) ++ lib.tables.map (·.name) ++ lib.unions.map (·.name) = ns at hf
      induction hf with
      | nil => rfl
      | cons hx _ ih =>
        rename_i n t _ _
        simp only [List.map_cons, ih]
        split at hx
        · cases hx; rfl
        · cases hx

/-- The number of lowered protocols equals the number of IR protocols. -/
theorem lowerIrToSchema_protocols_length {lib : IrLibrary} {protos : List FidlProtocol}
    {types : List (String × FidlType)} (h : lowerIrToSchema lib = .ok (protos, types)) :
    protos.length = lib.protocols.length :=
  (lowerIrToSchema_spec h).1.length_eq.symm

/-- Every lowered method of every lowered protocol has a non-zero 64-bit ordinal equal to its
    IR ordinal. -/
theorem lowerIrToSchema_method_ordinals {lib : IrLibrary} {protos : List FidlProtocol}
    {types : List (String × FidlType)} (h : lowerIrToSchema lib = .ok (protos, types)) :
    ∀ fp ∈ protos, ∀ fm ∈ fp.methods, fm.ordinal ≠ 0#64 ∧
      ∃ p ∈ lib.protocols, ∃ m ∈ p.methods, m.ordinal = fm.ordinal.toNat ∧ m.name = fm.name := by
  intro fp hfp fm hfm
  obtain ⟨p, hp, hpl⟩ := (lowerIrToSchema_spec h).1.exists_of_mem_right hfp
  obtain ⟨m, hm, hml⟩ := (lowerProtocol_spec hpl).2.2.exists_of_mem_right hfm
  have hs := lowerMethod_spec hml
  exact ⟨hs.2.2.2.2.2.1, p, hp, m, hm, hs.2.2.2.2.1.symm, hs.1.symm⟩

/-- Lowering is a function: any two successful runs on the same IR agree. -/
theorem lowerIrToSchema_deterministic {lib : IrLibrary}
    {r₁ r₂ : List FidlProtocol × List (String × FidlType)}
    (h₁ : lowerIrToSchema lib = .ok r₁) (h₂ : lowerIrToSchema lib = .ok r₂) : r₁ = r₂ := by
  rw [h₁] at h₂
  cases h₂
  rfl

/-! ### Translation-Validation Helpers -/

/-- `ordinalsDistinct` is a sound check for duplicate-free ordinal lists. -/
theorem ordinalsDistinct_nodup : ∀ {os : List Nat}, ordinalsDistinct os = true → os.Nodup
  | [], _ => List.nodup_nil
  | o :: os, h => by
    simp only [ordinalsDistinct, Bool.and_eq_true, Bool.not_eq_true'] at h
    refine List.nodup_cons.mpr ⟨?_, ordinalsDistinct_nodup h.2⟩
    intro hmem
    have : os.contains o = true := List.contains_iff_mem.mpr hmem
    rw [this] at h
    cases h.1

/-- `alignUp` never decreases its argument. -/
theorem le_alignUp (n a : Nat) : n ≤ alignUp n a := by
  unfold alignUp
  split
  · exact Nat.le_refl n
  · rename_i ha
    have hdm := Nat.div_add_mod (n + a - 1) a
    have hlt := Nat.mod_lt (n + a - 1) (by omega : a > 0)
    rw [Nat.mul_comm] at hdm
    generalize (n + a - 1) / a * a = q at *
    generalize (n + a - 1) % a = r at *
    omega

/-- `alignUp n a` is a multiple of `a` (for `a ≥ 2`; `a ≤ 1` is the identity). -/
theorem alignUp_dvd (n a : Nat) (ha : 1 < a) : a ∣ alignUp n a := by
  unfold alignUp
  split
  · omega
  · exact Nat.dvd_mul_left a _

/-- For any non-empty struct, `structLayout` produces an inline size at least as large as the
    raw end of its placed fields and divisible by the struct's natural alignment whenever
    alignment exceeds 1. -/
theorem structLayout_size_aligned (s0 : Nat × Nat) (rest : List (Nat × Nat)) :
    ((s0 :: rest).foldl (fun (acc : List Nat × Nat) s =>
      let off := alignUp acc.2 s.2
      (acc.1 ++ [off], off + s.1)) ([], 0)).2 ≤ (structLayout (s0 :: rest)).1 ∧
    (1 < (structLayout (s0 :: rest)).2.1 →
      (structLayout (s0 :: rest)).2.1 ∣ (structLayout (s0 :: rest)).1) := by
  simp only [structLayout, List.isEmpty_cons, Bool.false_eq_true, ↓reduceIte]
  exact ⟨le_alignUp _ _, fun ha => alignUp_dvd _ _ ha⟩

/-! ### Concrete Layout & Range-Validation Acceptance and Fail-Closed Rejection Theorems -/

private def primSh (n : Nat) : IrTypeShapeV2 :=
  { inlineSize := n, alignment := n, depth := 0, maxHandles := 0,
    maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }

private def structSh (sz al : Nat) (hasPad : Bool) : IrTypeShapeV2 :=
  { inlineSize := sz, alignment := al, depth := 0, maxHandles := 0,
    maxOutOfLine := 0, hasPadding := hasPad, hasFlexibleEnvelope := false }

/-- Valid `Padding3ByteMiddle` struct (`uint8` at offset 0 with 3 bytes inter-field padding,
    `uint32` at offset 4, total `inlineSize = 8`, `alignment = 4`, `hasPadding = true`). -/
private def padding3ByteMiddleIr : IrLibrary := {
  name := "test.layout"
  protocols := []
  tables := []
  unions := []
  enums := []
  bits := []
  structs := [{
    name := "test.layout/Padding3ByteMiddle"
    members := [
      { name := "a", type := .primitive "uint8" (primSh 1), fieldShape := { offset := 0, padding := 3 } },
      { name := "b", type := .primitive "uint32" (primSh 4), fieldShape := { offset := 4, padding := 0 } }
    ]
    resource := false
    isAnonymous := false
    shape := structSh 8 4 true
  }]
}

/-- Valid struct with 3-byte trailing alignment padding (`uint32` at 0, `uint8` at 4,
    total `inlineSize = 8`, `alignment = 4`, `hasPadding = true`). -/
private def trailingPaddingIr : IrLibrary := {
  name := "test.layout"
  protocols := []
  tables := []
  unions := []
  enums := []
  bits := []
  structs := [{
    name := "test.layout/TrailingPad"
    members := [
      { name := "a", type := .primitive "uint32" (primSh 4), fieldShape := { offset := 0, padding := 0 } },
      { name := "b", type := .primitive "uint8" (primSh 1), fieldShape := { offset := 4, padding := 3 } }
    ]
    resource := false
    isAnonymous := false
    shape := structSh 8 4 true
  }]
}

/-- Valid tightly-packed struct with zero inter-field or trailing padding (`hasPadding = false`). -/
private def noPaddingIr : IrLibrary := {
  name := "test.layout"
  protocols := []
  tables := []
  unions := []
  enums := []
  bits := []
  structs := [{
    name := "test.layout/NoPad"
    members := [
      { name := "a", type := .primitive "uint32" (primSh 4), fieldShape := { offset := 0, padding := 0 } },
      { name := "b", type := .primitive "uint32" (primSh 4), fieldShape := { offset := 4, padding := 0 } }
    ]
    resource := false
    isAnonymous := false
    shape := structSh 8 4 false
  }]
}

/-- Positive acceptance: valid inter-field-padded, trailing-padded, and unpadded structs pass
    `validateLayoutHints` and `lowerIrToSchema` (preserving 3-arg `FidlType.struct` `isResource`). -/
theorem valid_struct_layouts_accepted :
    validateLayoutHints padding3ByteMiddleIr = .ok () ∧
    lowerIrToSchema padding3ByteMiddleIr =
      .ok ([], [("test.layout/Padding3ByteMiddle",
        .struct 8 [
          { name := "a", ty := .prim .uint8, offset := 0 },
          { name := "b", ty := .prim .uint32, offset := 4 }
        ] false)]) ∧
    validateLayoutHints trailingPaddingIr = .ok () ∧
    (lowerIrToSchema trailingPaddingIr).isOk = true ∧
    validateLayoutHints noPaddingIr = .ok () ∧
    (lowerIrToSchema noPaddingIr).isOk = true :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩

/-- Negative rejection: moving `Padding3ByteMiddle`'s `uint32` field from aligned offset 4 to
    misaligned offset 1 (either in a 5-byte struct or an 8-byte struct) fails `validateLayoutHints`. -/
theorem misaligned_struct_field_offset_rejected :
    let bad5Byte : IrLibrary := {
      padding3ByteMiddleIr with
      structs := [{
        name := "test.layout/Padding3ByteMiddle"
        members := [
          { name := "a", type := .primitive "uint8" (primSh 1), fieldShape := { offset := 0, padding := 0 } },
          { name := "b", type := .primitive "uint32" (primSh 4), fieldShape := { offset := 1, padding := 0 } }
        ]
        resource := false
        isAnonymous := false
        shape := structSh 5 4 false
      }]
    }
    let bad8Byte : IrLibrary := {
      padding3ByteMiddleIr with
      structs := [{
        name := "test.layout/Padding3ByteMiddle"
        members := [
          { name := "a", type := .primitive "uint8" (primSh 1), fieldShape := { offset := 0, padding := 0 } },
          { name := "b", type := .primitive "uint32" (primSh 4), fieldShape := { offset := 1, padding := 3 } }
        ]
        resource := false
        isAnonymous := false
        shape := structSh 8 4 true
      }]
    }
    (validateLayoutHints bad5Byte).isOk = false ∧
    (validateLayoutHints bad8Byte).isOk = false := by
  decide +kernel

/-- Negative rejection: wrong `hasPadding` (`false` when inter-field or trailing padding exists,
    or `true` when no padding exists) fails `validateLayoutHints`. -/
theorem wrong_struct_hasPadding_rejected :
    let badFalseInterField : IrLibrary := {
      padding3ByteMiddleIr with
      structs := padding3ByteMiddleIr.structs.map fun s =>
        { s with shape := { s.shape with hasPadding := false } }
    }
    let badFalseTrailing : IrLibrary := {
      trailingPaddingIr with
      structs := trailingPaddingIr.structs.map fun s =>
        { s with shape := { s.shape with hasPadding := false } }
    }
    let badTrueNoPadding : IrLibrary := {
      noPaddingIr with
      structs := noPaddingIr.structs.map fun s =>
        { s with shape := { s.shape with hasPadding := true } }
    }
    (validateLayoutHints badFalseInterField).isOk = false ∧
    (validateLayoutHints badFalseTrailing).isOk = false ∧
    (validateLayoutHints badTrueNoPadding).isOk = false := by
  decide +kernel

/-- Negative rejection: wrong struct `inlineSize` omitting trailing alignment padding
    (`inlineSize = 5` instead of `8` on `{ uint32 @ 0, uint8 @ 4 }`) fails `validateLayoutHints`. -/
theorem wrong_struct_inlineSize_missing_trailing_padding_rejected :
    let badNoTrailingPad : IrLibrary := {
      trailingPaddingIr with
      structs := [{
        name := "test.layout/TrailingPad"
        members := [
          { name := "a", type := .primitive "uint32" (primSh 4), fieldShape := { offset := 0, padding := 0 } },
          { name := "b", type := .primitive "uint8" (primSh 1), fieldShape := { offset := 4, padding := 0 } }
        ]
        resource := false
        isAnonymous := false
        shape := structSh 5 4 false
      }]
    }
    let badSizeOnly : IrLibrary := {
      trailingPaddingIr with
      structs := trailingPaddingIr.structs.map fun s =>
        { s with shape := { s.shape with inlineSize := 5 } }
    }
    (validateLayoutHints badNoTrailingPad).isOk = false ∧
    (validateLayoutHints badSizeOnly).isOk = false := by
  decide +kernel

private def mkEnumTestLib (subtype : String) (sz : Nat) (strict : Bool)
    (vals : List (String × String)) : IrLibrary := {
  name := "test.enum"
  protocols := []
  tables := []
  unions := []
  bits := []
  enums := [{
    name := "test.enum/E"
    subtype := subtype
    strict := strict
    members := vals.map fun (n, v) => { name := n, value := v }
  }]
  structs := [{
    name := "test.enum/Holder"
    members := [{
      name := "e"
      type := .identifier "test.enum/E" false (primSh sz)
      fieldShape := { offset := 0, padding := 0 }
    }]
    resource := false
    isAnonymous := false
    shape := structSh sz sz false
  }]
}

private def mkBitsTestLib (subtype : String) (sz : Nat) (strict : Bool)
    (mask : Nat) (vals : List (String × String)) : IrLibrary := {
  name := "test.bits"
  protocols := []
  tables := []
  unions := []
  enums := []
  bits := [{
    name := "test.bits/B"
    subtype := subtype
    strict := strict
    mask := mask
    members := vals.map fun (n, v) => { name := n, value := v }
  }]
  structs := [{
    name := "test.bits/Holder"
    members := [{
      name := "b"
      type := .identifier "test.bits/B" false (primSh sz)
      fieldShape := { offset := 0, padding := 0 }
    }]
    resource := false
    isAnonymous := false
    shape := structSh sz sz false
  }]
}

private def u32BoundaryEnumIr : IrLibrary :=
  mkEnumTestLib "uint32" 4 true [("ZERO", "0"), ("MAX", "4294967295")]

private def i8BoundaryEnumIr : IrLibrary :=
  mkEnumTestLib "int8" 1 true [("MIN", "-128"), ("NEG1", "-1"), ("ZERO", "0"), ("MAX", "127")]

private def u32BoundaryBitsIr : IrLibrary :=
  mkBitsTestLib "uint32" 4 true 0x80000001 [("LO", "1"), ("HI", "2147483648")]

/-- Positive acceptance: boundary in-range unsigned (`uint32` `0` and `4294967295`) and signed
    (`int8` `-128`, `-1`, `0`, `127` -> two's-complement `[0, 127, 128, 255]`) enum and bits
    declarations pass `validateLayoutHints` and `lowerIrToSchema`. -/
theorem valid_boundary_enum_and_bits_accepted :
    validateLayoutHints u32BoundaryEnumIr = .ok () ∧
    lowerIrToSchema u32BoundaryEnumIr =
      .ok ([], [("test.enum/Holder",
        .struct 4 [{ name := "e", ty := .strictEnum .uint32 [0, 4294967295], offset := 0 }] false)]) ∧
    validateLayoutHints i8BoundaryEnumIr = .ok () ∧
    lowerIrToSchema i8BoundaryEnumIr =
      .ok ([], [("test.enum/Holder",
        .struct 1 [{ name := "e", ty := .strictEnum .int8 [0, 127, 128, 255], offset := 0 }] false)]) ∧
    validateLayoutHints u32BoundaryBitsIr = .ok () ∧
    lowerIrToSchema u32BoundaryBitsIr =
      .ok ([], [("test.bits/Holder",
        .struct 4 [{ name := "b", ty := .strictBits .uint32 0x80000001, offset := 0 }] false)]) :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩

/-- Negative rejection: out-of-range enum and bits literals (`4294967296` and `-1` on `uint32`,
    `128` and `-129` on `int8`, and out-of-range/negative `uint32` bits masks and members) fail
    closed in BOTH `validateLayoutHints` and `lowerIrToSchema` (strict and flexible). -/
theorem out_of_range_enum_and_bits_rejected :
    let u32OverflowStrict := mkEnumTestLib "uint32" 4 true [("OOB", "4294967296")]
    let u32OverflowFlex := mkEnumTestLib "uint32" 4 false [("OOB", "4294967296")]
    let u32NegStrict := mkEnumTestLib "uint32" 4 true [("NEG", "-1")]
    let u32NegFlex := mkEnumTestLib "uint32" 4 false [("NEG", "-1")]
    let i8OverflowStrict := mkEnumTestLib "int8" 1 true [("OOB", "128")]
    let i8OverflowFlex := mkEnumTestLib "int8" 1 false [("OOB", "128")]
    let i8UnderflowStrict := mkEnumTestLib "int8" 1 true [("OOB", "-129")]
    let i8UnderflowFlex := mkEnumTestLib "int8" 1 false [("OOB", "-129")]
    let bitsMaskOverflow := mkBitsTestLib "uint32" 4 true 4294967296 [("A", "1")]
    let bitsValOverflow := mkBitsTestLib "uint32" 4 false 1 [("OOB", "4294967296")]
    let bitsValNeg := mkBitsTestLib "uint32" 4 true 1 [("NEG", "-1")]
    (validateLayoutHints u32OverflowStrict).isOk = false ∧
    (lowerIrToSchema u32OverflowStrict).isOk = false ∧
    (validateLayoutHints u32OverflowFlex).isOk = false ∧
    (lowerIrToSchema u32OverflowFlex).isOk = false ∧
    (validateLayoutHints u32NegStrict).isOk = false ∧
    (lowerIrToSchema u32NegStrict).isOk = false ∧
    (validateLayoutHints u32NegFlex).isOk = false ∧
    (lowerIrToSchema u32NegFlex).isOk = false ∧
    (validateLayoutHints i8OverflowStrict).isOk = false ∧
    (lowerIrToSchema i8OverflowStrict).isOk = false ∧
    (validateLayoutHints i8OverflowFlex).isOk = false ∧
    (lowerIrToSchema i8OverflowFlex).isOk = false ∧
    (validateLayoutHints i8UnderflowStrict).isOk = false ∧
    (lowerIrToSchema i8UnderflowStrict).isOk = false ∧
    (validateLayoutHints i8UnderflowFlex).isOk = false ∧
    (lowerIrToSchema i8UnderflowFlex).isOk = false ∧
    (validateLayoutHints bitsMaskOverflow).isOk = false ∧
    (lowerIrToSchema bitsMaskOverflow).isOk = false ∧
    (validateLayoutHints bitsValOverflow).isOk = false ∧
    (lowerIrToSchema bitsValOverflow).isOk = false ∧
    (validateLayoutHints bitsValNeg).isOk = false ∧
    (lowerIrToSchema bitsValNeg).isOk = false :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
   rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

end FidlgenCurry.LowerProofs
