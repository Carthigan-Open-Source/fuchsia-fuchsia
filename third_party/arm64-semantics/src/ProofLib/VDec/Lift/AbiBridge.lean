/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnSound
import ProofLib.VDec.IR.Tactics

/-!
# Generic `AbiSpec ↔ IRCallSpec` & `CalleeAbiEnv` Bridge Combinators (`VDec.Lift.AbiBridge`)
Untrusted (`Role::Proof`, `0` TCB edits) bridge lifting `Carbon.AbiSpec` (`0..8` `i64` args,
`0..2` `i64` rets, plus `x8` `sret` and mixed GPR/SIMD entry locations) into `VDec.IR.IRCallSpec`,
building `CalleeEnv`/`CalleeAbiEnv`, and wrapping `liftFnAtom_sound` / `liftFnAtom_sound_alloca`.
-/
public section
set_option autoImplicit false
namespace VDec.Lift
open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 0. `AbiCallOk` Consequence Helpers -/

theorem abiCallOk_conseq_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {spec target : AbiSpec} {flavor : AbiFlavor}
    (hneed : spec.stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ spec.pre rb)
    (hpost : ∀ rb rb', spec.post rb rb' ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx target flavor := by
  refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
  have hdup :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ target.pre rb) ⊢
        (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
    conv => lhs; rw [pers_dup ctx]
    have hperm :
        ((ctx ∗ ctx) ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ target.pre rb) =
          ((ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap) ∗ (ctx ∗ target.pre rb)) := by sep_perm
    rw [hperm]
    exact Entails.trans (sepConj_mono_right _ (hpre rb)) (by sep_perm)
  refine Reaches.conseq hdup
    (fun _ => sepConj_mono_right _ (sepExists_mono fun rb' =>
      sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (hpost rb rb')))))
    (AbiCallOk.def_iff.mp hok rb cap hsp (Nat.le_trans hneed hle))

theorem abiCallOk_conseq_bupd
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {spec target : AbiSpec} {flavor : AbiFlavor}
    (hneed : spec.stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ spec.pre rb)
    (hpost : ∀ rb rb', spec.post rb rb' ⊢ |==> target.post rb rb')
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx target flavor := by
  refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
  refine Reaches.bupd_post (Reaches.conseq
    (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (hpre rb))))
    (fun _ => ?_)
    (AbiCallOk.def_iff.mp hok rb cap hsp (Nat.le_trans hneed hle)))
  refine Entails.trans ?_ (bupd_frame_l _ _)
  refine sepConj_mono_right _ (Entails.trans (sepExists_mono fun rb' => ?_) (bupd_sepExists _))
  refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (hpost rb rb')))) ?_
  let frame : SepProp := ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap
  exact Entails.trans (by dsimp only [frame]; sep_perm)
    (Entails.trans (bupd_frame_l frame (target.post rb rb'))
      (bupd_mono (by dsimp only [frame]; sep_perm)))

theorem abiCallOk_conseq_bupd_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {spec target : AbiSpec} {flavor : AbiFlavor}
    (hneed : spec.stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ spec.pre rb)
    (hpost : ∀ rb rb', spec.post rb rb' ⊢ |==> target.post rb rb')
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx target flavor := by
  refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
  have hdup :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ target.pre rb) ⊢
        (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
    conv => lhs; rw [pers_dup ctx]
    have hperm :
        ((ctx ∗ ctx) ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ target.pre rb) =
          ((ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap) ∗ (ctx ∗ target.pre rb)) := by sep_perm
    rw [hperm]
    exact Entails.trans (sepConj_mono_right _ (hpre rb)) (by sep_perm)
  refine Reaches.bupd_post (Reaches.conseq hdup
    (fun _ => ?_)
    (AbiCallOk.def_iff.mp hok rb cap hsp (Nat.le_trans hneed hle)))
  refine Entails.trans ?_ (bupd_frame_l _ _)
  refine sepConj_mono_right _ (Entails.trans (sepExists_mono fun rb' => ?_) (bupd_sepExists _))
  refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (hpost rb rb')))) ?_
  let frame : SepProp := ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap
  exact Entails.trans (by dsimp only [frame]; sep_perm)
    (Entails.trans (bupd_frame_l frame (target.post rb rb'))
      (bupd_mono (by dsimp only [frame]; sep_perm)))

/-! ## 1. Register Packing & Standard ABI Locations -/
@[expose] def packArgsAux (rb : MachineRegs) : Nat → Nat → List Val → Option MachineRegs
  | _, 0, [] => some rb | i, n + 1, .i64 v :: rest => packArgsAux (rb.writeReg64 (.gpr (BitVec.ofNat 5 i)) v) (i + 1) n rest
  | _, _, _ => none
@[expose] def regsOfArgs : List Val → MachineRegs
  | [] => {}
  | [.i64 a0] => { x0 := a0 }
  | [.i64 a0, .i64 a1] => { x0 := a0, x1 := a1 }
  | [.i64 a0, .i64 a1, .i64 a2] => { x0 := a0, x1 := a1, x2 := a2 }
  | [.i64 a0, .i64 a1, .i64 a2, .i64 a3] => { x0 := a0, x1 := a1, x2 := a2, x3 := a3 }
  | [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] =>
      { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 }
  | [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] =>
      { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 }
  | [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] =>
      { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 }
  | [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] =>
      { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 }
  | args => (packArgsAux {} 0 args.length args).getD {}
theorem regsOfArgs_eq_packArgsAux (args : List Val) :
    regsOfArgs args = (packArgsAux {} 0 args.length args).getD {} := by
  unfold regsOfArgs
  split <;> rfl
@[expose] def regsOfRets : List Val → MachineRegs
  | [] => {} | [.i64 r0] => { x0 := r0 } | [.i64 r0, .i64 r1] => { x0 := r0, x1 := r1 } | _ => {}
@[expose] def readCallArgVals (rb : MachineRegs) (n : Nat) : List Val :=
  (List.range n).map fun i => .i64 (rb.readReg64 (.gpr (BitVec.ofNat 5 i)))
@[expose] def abiEntryLocs (n : Nat) : List (Loc × Ty) := (List.range n).map fun i => (.gpr (BitVec.ofNat 5 i), .i64)
@[expose] def abiRetRegs (r : Nat) : List (Reg × Ty) := (List.range r).map fun i => (.gpr (BitVec.ofNat 5 i), .i64)
private theorem valsMatchCallArgs_aux {rb : MachineRegs} :
    ∀ (i n : Nat) {args : List Val}, valsMatchCallArgs rb i n args →
      args = (List.range n).map (fun k => .i64 (rb.readReg64 (.gpr (BitVec.ofNat 5 (i + k)))))
  | _, 0, [], _ => rfl | _, 0, _ :: _, h | _, _ + 1, [], h => False.elim h
  | i, n + 1, .i64 _ :: _, ⟨hv, hr⟩ => by rw [← hv, valsMatchCallArgs_aux (i + 1) n hr]; simp [List.range_succ_eq_map, Nat.add_assoc, Nat.add_comm 1]
  | _, _ + 1, .i32 _ :: _, h | _, _ + 1, .v128 _ :: _, h | _, _ + 1, .flags _ :: _, h => False.elim h
theorem valsMatchCallArgs_eq {rb : MachineRegs} {n : Nat} {args : List Val} (h : valsMatchCallArgs rb 0 n args) :
    args = readCallArgVals rb n := by simpa [readCallArgVals] using valsMatchCallArgs_aux 0 n h

private theorem valsMatchEntryLocs_map_self {rb : MachineRegs} :
    ∀ (idxs : List (BitVec 5)),
      valsMatchEntryLocs rb (idxs.map fun i => (.gpr i, .i64)) (idxs.map fun i => .i64 (rb.readReg64 (.gpr i)))
  | [] => trivial | _ :: is => ⟨rfl, valsMatchEntryLocs_map_self is⟩
private theorem valsMatchEntryLocs_map_eq {rb : MachineRegs} :
    ∀ (idxs : List (BitVec 5)) {args : List Val},
      valsMatchEntryLocs rb (idxs.map fun i => (.gpr i, .i64)) args →
      args = idxs.map fun i => .i64 (rb.readReg64 (.gpr i))
  | [], [], _ => rfl | [], _ :: _, h | _ :: _, [], h => False.elim h
  | _ :: is, .i64 _ :: _, ⟨hv, hr⟩ => by rw [← hv, valsMatchEntryLocs_map_eq is hr]; rfl
  | _ :: _, .i32 _ :: _, h | _ :: _, .v128 _ :: _, h | _ :: _, .flags _ :: _, h => False.elim h
theorem valsMatchEntryLocs_self (n : Nat) (rb : MachineRegs) :
    valsMatchEntryLocs rb (abiEntryLocs n) (readCallArgVals rb n) := by
  simpa [abiEntryLocs, readCallArgVals, List.map_map, Function.comp_def] using
    valsMatchEntryLocs_map_self (rb := rb) ((List.range n).map (BitVec.ofNat 5))
theorem valsMatchEntryLocs_eq {rb : MachineRegs} {n : Nat} {args : List Val}
    (h : valsMatchEntryLocs rb (abiEntryLocs n) args) : args = readCallArgVals rb n := by
  have h' : valsMatchEntryLocs rb (((List.range n).map (BitVec.ofNat 5)).map fun i => (.gpr i, .i64)) args := by
    simpa [abiEntryLocs, List.map_map, Function.comp_def] using h
  simpa [readCallArgVals, List.map_map, Function.comp_def] using valsMatchEntryLocs_map_eq _ h'

private theorem valsMatchRetRegs_map_eq {rb : MachineRegs} :
    ∀ (regs : List Reg) {rets : List Val},
      valsMatchRetRegs rb (regs.map fun r => (r, .i64)) rets → rets = regs.map fun r => .i64 (rb.readReg64 r)
  | [], [], _ => rfl | [], _ :: _, h | _ :: _, [], h => False.elim h
  | _ :: rs, .i64 _ :: _, ⟨hv, hr⟩ => by rw [← hv, valsMatchRetRegs_map_eq rs hr]; rfl
  | _ :: _, .i32 _ :: _, h | _ :: _, .v128 _ :: _, h | _ :: _, .flags _ :: _, h => False.elim h
theorem valsMatchRetRegs_eq {rb : MachineRegs} {r : Nat} {rets : List Val}
    (hr : r ≤ 2) (h : valsMatchRetRegs rb (abiRetRegs r) rets) : rets = readCallRetVals rb r := by
  match r with
  | 0 => exact valsMatchRetRegs_map_eq [] h | 1 => exact valsMatchRetRegs_map_eq [.gpr 0#5] h
  | 2 => exact valsMatchRetRegs_map_eq [.gpr 0#5, .gpr 1#5] h | _ + 3 => omega

/-! ## 2. Direct `AbiSpec → IRCallSpec` Lifting -/

@[expose] def abiCallPre (s : AbiSpec) (argCount : Nat) (args : List Val) : SepProp :=
  Option.elim (packArgsAux {} 0 argCount args) ⌜False⌝ s.pre
@[expose] def abiCallPost (s : AbiSpec) (args : List Val) : Nat → List Val → SepProp
  | 0, [] => s.post (regsOfArgs args) {} | 1, [.i64 r0] => s.post (regsOfArgs args) { x0 := r0 }
  | 2, [.i64 r0, .i64 r1] => s.post (regsOfArgs args) { x0 := r0, x1 := r1 } | _, _ => ⌜False⌝
/-- Lift a `Carbon.AbiSpec` (`0..6` `i64` args, `0..2` `i64` rets) directly into `IRCallSpec`. -/
@[expose] def abiCallSpec (argCount retCount : Nat) (s : AbiSpec) : IRCallSpec :=
  { pre := abiCallPre s argCount, post := fun args rv => abiCallPost s args retCount rv }
/-- Return-arity-polymorphic postcondition adapter for indirect calls (`BLR` / tail `BR`),
    matching `abiCallPost` identically when `args.length = argCount` and `rv.length = retCount`. -/
@[expose] def abiCallPostAddr (s : AbiSpec) (argCount retCount : Nat) (args rv : List Val) : SepProp :=
  if args.length == argCount then
    match retCount, rv with
    | 0, _ => s.post (regsOfArgs args) {}
    | 1, .i64 r0 :: _ => s.post (regsOfArgs args) { x0 := r0 }
    | 1, [] => ∃ₛ r0 : BitVec 64, s.post (regsOfArgs args) { x0 := r0 }
    | 2, [.i64 r0, .i64 r1] => s.post (regsOfArgs args) { x0 := r0, x1 := r1 }
    | 2, [.i64 r0] => ∃ₛ r1 : BitVec 64, s.post (regsOfArgs args) { x0 := r0, x1 := r1 }
    | 2, [] => ∃ₛ r0 : BitVec 64, ∃ₛ r1 : BitVec 64, s.post (regsOfArgs args) { x0 := r0, x1 := r1 }
    | _, _ => ⌜True⌝
  else ⌜True⌝
/-- Lift a `Carbon.AbiSpec` (`0..6` `i64` args, `0..2` `i64` rets) into an `IRCallSpec` suitable for
    `CalleeEnv.hasCallAddr` and `calleeAddrOk_abi` (supports any caller `argCount ≤ 8, retCount ≤ 2`). -/
@[expose] def abiCallSpecAddr (argCount retCount : Nat) (s : AbiSpec) : IRCallSpec :=
  { pre := abiCallPre s argCount, post := fun args rv => abiCallPostAddr s argCount retCount args rv }
/-- Witness that `s` inspects only `x0..x(argCount-1)` and `x0..x(retCount-1)`; `{}` discharges standard specs. -/
structure OnlyArgsRets (argCount retCount : Nat) (s : AbiSpec) : Prop where
  pre_eq : ∀ rb : MachineRegs, s.pre (regsOfArgs (readCallArgVals rb argCount)) = s.pre rb := by intro _; rfl
  post_eq : ∀ rb rb' : MachineRegs,
    s.post (regsOfArgs (readCallArgVals rb argCount)) (regsOfRets (readCallRetVals rb' retCount)) =
      s.post rb rb' := by intro _ _; rfl
private theorem onlyArgsRets_frame {n r : Nat} {s : AbiSpec} (h : OnlyArgsRets n r s)
    (upd : MachineRegs → BitVec 64 → MachineRegs)
    (hargs : ∀ rb v, readCallArgVals (upd rb v) n = readCallArgVals rb n) :
    (∀ rb v, s.pre (upd rb v) = s.pre rb) ∧ (∀ rb rb' v, s.post (upd rb v) rb' = s.post rb rb') :=
  ⟨fun rb v => by rw [← h.pre_eq (upd rb v), hargs, h.pre_eq],
   fun rb rb' v => by rw [← h.post_eq (upd rb v) rb', hargs, h.post_eq]⟩
theorem OnlyArgsRets.frameX30 {n r : Nat} {s : AbiSpec} (hn : n ≤ 8) (h : OnlyArgsRets n r s) : s.FrameX30 :=
  onlyArgsRets_frame h (fun rb v => { rb with x30 := v }) fun _ _ => by
    match n with | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 => rfl | _ + 9 => omega
theorem OnlyArgsRets.frameX16 {n r : Nat} {s : AbiSpec} (hn : n ≤ 8) (h : OnlyArgsRets n r s) : s.FrameX16 :=
  onlyArgsRets_frame h (fun rb v => { rb with x16 := v }) fun _ _ => by
    match n with | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 => rfl | _ + 9 => omega
private theorem packArgsAux_read {n : Nat} (rb0 : MachineRegs) :
    ∀ (i : Nat) (rb : MachineRegs),
      ∃ out, packArgsAux rb i n ((List.range n).map fun k => .i64 (rb0.readReg64 (.gpr (BitVec.ofNat 5 (i + k))))) = some out := by
  induction n with
  | zero => intro _ rb; exact ⟨rb, rfl⟩
  | succ m ih =>
    intro i rb; rw [List.range_succ_eq_map, List.map_cons, List.map_map]
    simpa [packArgsAux, Function.comp_def, Nat.add_assoc, Nat.add_comm 1] using
      ih (i + 1) (rb.writeReg64 (.gpr (BitVec.ofNat 5 i)) (rb0.readReg64 (.gpr (BitVec.ofNat 5 (i + 0)))))
private theorem abiCallPre_read (n : Nat) (s : AbiSpec) (rb : MachineRegs) :
    abiCallPre s n (readCallArgVals rb n) = s.pre (regsOfArgs (readCallArgVals rb n)) := by
  obtain ⟨out, hout⟩ := packArgsAux_read (n := n) rb 0 {}
  have hlen : (readCallArgVals rb n).length = n := by simp [readCallArgVals]
  have hout' : packArgsAux {} 0 n (readCallArgVals rb n) = some out := by simpa [readCallArgVals] using hout
  rw [regsOfArgs_eq_packArgsAux, hlen]
  simp only [abiCallPre, hout']; rfl
private theorem abiCallPost_read {r : Nat} (hr : r ≤ 2) (s : AbiSpec) (args : List Val) (rb' : MachineRegs) :
    abiCallPost s args r (readCallRetVals rb' r) = s.post (regsOfArgs args) (regsOfRets (readCallRetVals rb' r)) := by
  match r with | 0 | 1 | 2 => rfl | _ + 3 => omega
theorem abiCallPre_entails_of_only {n r : Nat} {s : AbiSpec} (honly : OnlyArgsRets n r s)
    {rb : MachineRegs} {args : List Val} (hargs : valsMatchCallArgs rb 0 n args) :
    (abiCallSpec n r s).pre args ⊢ s.pre rb := by
  rw [valsMatchCallArgs_eq hargs]; change abiCallPre s n (readCallArgVals rb n) ⊢ s.pre rb
  rw [abiCallPre_read, honly.pre_eq]; exact Entails.rfl
theorem abiCallPost_entails_of_only {n r : Nat} {s : AbiSpec} (hr : r ≤ 2) (honly : OnlyArgsRets n r s)
    {rb rb' : MachineRegs} {args : List Val} (hargs : valsMatchCallArgs rb 0 n args) :
    s.post rb rb' ⊢ (abiCallSpec n r s).post args (readCallRetVals rb' r) := by
  rw [valsMatchCallArgs_eq hargs]
  change s.post rb rb' ⊢ abiCallPost s (readCallArgVals rb n) r (readCallRetVals rb' r)
  rw [abiCallPost_read hr, honly.post_eq]; exact Entails.rfl

/-! ## 3. `CalleeEnv` & `CalleeAbiEnv` Builders -/

@[expose] def calleePredAt : List (IRCallSpec → Prop) → SymId → IRCallSpec → Prop
  | [], _ => fun _ => False | P :: _, 0 => P | _ :: rest, n + 1 => calleePredAt rest n
@[expose] def symAddrOfSigs (pl : LinkPlacement) (symSigs : List (TargetRef × Nat × Nat)) (i : SymId) : BitVec 64 :=
  match symSigs[i]? with | some (t, _, _) => pl.targetBase t | none => 0#64
@[expose] def calleeEnvOfList (pl : LinkPlacement) (symSigs : List (TargetRef × Nat × Nat))
    (specs : List (IRCallSpec → Prop)) : CalleeEnv :=
  { symAddr := symAddrOfSigs pl symSigs, hasCall := calleePredAt specs }
@[expose] def calleeEnvOfListWithAddr (pl : LinkPlacement) (symSigs : List (TargetRef × Nat × Nat))
    (specs : List (IRCallSpec → Prop)) (addrSpecs : BitVec 64 → IRCallSpec → Prop) : CalleeEnv :=
  { symAddr := symAddrOfSigs pl symSigs, hasCall := calleePredAt specs, hasCallAddr := addrSpecs }
@[expose] def calleeEnvEmpty (pl : LinkPlacement) (symSigs : List (TargetRef × Nat × Nat) := []) : CalleeEnv :=
  calleeEnvOfList pl symSigs []
theorem callTarget_eq_targetBase_of_noVeneers {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {target : TargetRef}
    (hnoVen : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = target → pl.veneerAt atom.id r.offset = none)
    (hreloc : ∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = 0 ∧ r.target = target) :
    pl.callTarget atom.id off target = pl.targetBase target := by
  rcases hreloc with ⟨r, hr, hkind, _, htgt⟩; unfold relocSiteAt at hr
  have hoff : r.offset = off := by simpa [beq_iff_eq] using List.find?_some hr
  rw [← hoff]; simp [LinkPlacement.callTarget, hnoVen r (List.mem_of_find?_eq_some hr) hkind htgt]
theorem callTarget_eq_symAddr_of_noVeneers {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {symName : String}
    (hnoVen : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = .sym symName false → pl.veneerAt atom.id r.offset = none)
    (hreloc : ∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = 0 ∧ r.target = .sym symName false) :
    pl.callTarget atom.id off (.sym symName false) = pl.symAddr symName :=
  callTarget_eq_targetBase_of_noVeneers hnoVen hreloc

theorem callTargetAddend_eq_targetBase_of_noVeneers {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {sigTarget target : TargetRef} {addend : Int}
    (hnoVen : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) →
      effectiveCallTarget r.target r.addend = sigTarget → pl.veneerAt atom.id r.offset = none)
    (heff : effectiveCallTarget target addend = sigTarget)
    (hva : validCallAddend target addend = true)
    (hreloc : ∃ r, relocSiteAt atom.relocs off = some r ∧
      (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = addend ∧ r.target = target) :
    pl.callTargetAddend atom.id off target addend = pl.targetBase sigTarget := by
  rcases hreloc with ⟨r, hr, hkind, hadd, htgt⟩; unfold relocSiteAt at hr
  have hoff : r.offset = off := by simpa [beq_iff_eq] using List.find?_some hr
  have heff_r : effectiveCallTarget r.target r.addend = sigTarget := by rw [htgt, hadd]; exact heff
  rw [← hoff]
  simp only [LinkPlacement.callTargetAddend, hnoVen r (List.mem_of_find?_eq_some hr) hkind heff_r,
    Option.getD_none, resolveTarget_eq_targetBase_effectiveCallTarget pl hva, heff]

/-- Whether a `TargetRef` has zero section offset (`.sym _ _` or `.atom _ 0`). -/
@[expose] def isZeroOffTarget : TargetRef → Bool
  | .atom _ 0 => true
  | .sym _ _ => true
  | .atom _ (_ + 1) => false

private theorem effectiveCallTarget_eq_of_zero {sigTarget target : TargetRef} {addend : Int}
    (heff : effectiveCallTarget target addend = sigTarget) (hva : validCallAddend target addend = true)
    (hz : isZeroOffTarget sigTarget = true) :
    target = sigTarget ∧ addend = 0 := by
  cases target with
  | sym name weak =>
    have h0 : addend = 0 := by simpa [validCallAddend] using hva
    simp only [effectiveCallTarget] at heff
    exact ⟨heff, h0⟩
  | atom id secOff =>
    have hnn : 0 ≤ addend := by simpa [validCallAddend] using hva
    simp only [effectiveCallTarget, hnn, ↓reduceIte] at heff
    subst heff
    cases hsum : secOff + addend.toNat with
    | zero =>
      have hs0 : secOff = 0 := by omega
      have ha0 : addend.toNat = 0 := by omega
      have h0 : addend = 0 := by omega
      subst hs0; subst h0; exact ⟨rfl, rfl⟩
    | succ k =>
      simp [isZeroOffTarget, hsum] at hz

private theorem isUndefWeakTarget_of_effective {pl : LinkPlacement} {sigTarget target : TargetRef} {addend : Int}
    (heff : effectiveCallTarget target addend = sigTarget) (hva : validCallAddend target addend = true)
    (hndef : pl.isUndefWeakTarget sigTarget = false) :
    pl.isUndefWeakTarget target = false := by
  cases target with
  | atom _ _ => rfl
  | sym name weak =>
    have h0 : addend = 0 := by simpa [validCallAddend] using hva
    simp only [effectiveCallTarget] at heff
    rw [heff]; exact hndef

section CalleeBuilders
variable {onExit : ProcessOutcome → Prop} {atom : CodeAtom} {pl : LinkPlacement}
  {ctx : SepProp} {maxCalleeStack : Nat} {symSigs : List (TargetRef × Nat × Nat)}
  {sretSyms : List SymId} {flavor : AbiFlavor}
@[expose] def CalleeEntryOk (onExit : ProcessOutcome → Prop) (atom : CodeAtom) (pl : LinkPlacement)
    (ctx : SepProp) (maxCalleeStack : Nat) (symSigs : List (TargetRef × Nat × Nat))
    (symId : SymId) (P : IRCallSpec → Prop) (sretSyms : List SymId := [])
    (flavor : AbiFlavor := .sysv) : Prop :=
  ∀ (off : Nat) (target : TargetRef) (argCount retCount : Nat) (irSpec : IRCallSpec),
    P irSpec → symSigs[symId]? = some (target, argCount, retCount) →
    (match target with
     | .atom id 0 =>
         if id == atom.id then
           (∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = 0 ∧ r.target = .atom id 0) ∨
           relocSiteAt atom.relocs off = none
         else
           ∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = 0 ∧ r.target = .atom id 0
     | .atom id (k + 1) =>
         ∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧
           validCallAddend r.target r.addend = true ∧ effectiveCallTarget r.target r.addend = .atom id (k + 1)
     | .sym name weak =>
         ∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = 0 ∧ r.target = .sym name weak) →
    argCount ≤ 8 → retCount ≤ 2 →
    pl.isUndefWeakTarget target = false ∧
    ∃ abiSpec : AbiSpec, abiSpec.FrameX30 ∧ abiSpec.stackNeed ≤ maxCalleeStack ∧
      AbiCallOk onExit
        (match target with
         | .atom id 0 =>
             if id == atom.id then
               match relocSiteAt atom.relocs off with
               | some _ => pl.callTarget atom.id off target
               | none => pl.atomAddr atom.id
             else pl.callTarget atom.id off target
         | .atom _ (_ + 1) =>
             match relocSiteAt atom.relocs off with
             | some r => pl.callTargetAddend atom.id off r.target r.addend
             | none => pl.targetBase target
         | .sym _ _ => pl.callTarget atom.id off target)
        ctx abiSpec flavor ∧
      (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
      (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → CalleeSavedPreservedFor flavor rb rb' →
        abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount))
/-- Data-symbol entry `(target, 0, 0)` used only by `adrpAdd` (never called via `.call26`/`.jump26`). -/
theorem calleeEntryOk_data {symId : SymId} :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId (fun _ => False) sretSyms flavor :=
  fun _ _ _ _ _ h => False.elim h
theorem calleeEntryOk_abi_atTargetAddend {symId : SymId} {sigTarget : TargetRef} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} (hsig : symSigs[symId]? = some (sigTarget, argCount, retCount))
    (hok : ∀ off target addend irSpec,
      effectiveCallTarget target addend = sigTarget →
      validCallAddend target addend = true →
      (∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = addend ∧ r.target = target) →
      P irSpec → ∃ abiSpec : AbiSpec,
        irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.callTargetAddend atom.id off target addend) ctx abiSpec flavor)
    (hself : ∀ off irSpec, sigTarget = .atom atom.id 0 → relocSiteAt atom.relocs off = none →
      P irSpec → ∃ abiSpec : AbiSpec,
        irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hndef : pl.isUndefWeakTarget sigTarget = false := by first | rfl | decide)
    (hnotSret : sretSyms.contains symId = false := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor := by
  have hmk : ∀ (addr : BitVec 64) (irSpec : IRCallSpec) (abiSpec : AbiSpec),
      irSpec = abiCallSpec argCount retCount abiSpec →
      OnlyArgsRets argCount retCount abiSpec →
      abiSpec.stackNeed ≤ maxCalleeStack →
      AbiCallOk onExit addr ctx abiSpec flavor →
      ∃ abiSpec : AbiSpec, abiSpec.FrameX30 ∧ abiSpec.stackNeed ≤ maxCalleeStack ∧
        AbiCallOk onExit addr ctx abiSpec flavor ∧
        (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
        (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → CalleeSavedPreservedFor flavor rb rb' →
          abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount)) := by
    intro addr irSpec abiSpec heq honly hstack habi
    subst heq
    exact ⟨abiSpec, honly.frameX30 harg, hstack, habi,
      fun _ _ h => abiCallPre_entails_of_only honly (by rw [valsMatchCallArgsBy, hnotSret] at h; exact h),
      fun _ _ _ h _ => abiCallPost_entails_of_only hret honly (by rw [valsMatchCallArgsBy, hnotSret] at h; exact h)⟩
  intro off tgt ac rc irSpec hP hsig' hrel _ _
  rw [hsig] at hsig'; simp only [Option.some.injEq, Prod.mk.injEq] at hsig'; rcases hsig' with ⟨rfl, rfl, rfl⟩
  cases sigTarget with
  | sym name weak =>
    obtain ⟨abiSpec, heq, honly, hstack, habi⟩ :=
      hok off (.sym name weak) 0 irSpec rfl rfl hrel hP
    exact ⟨hndef, hmk _ irSpec abiSpec heq honly hstack
      (by simpa [LinkPlacement.callTargetAddend, LinkPlacement.callTarget] using habi)⟩
  | atom id secOff =>
    cases secOff with
    | zero =>
      dsimp only at hrel ⊢
      by_cases hid : (id == atom.id) = true
      · rw [hid] at hrel ⊢; simp only [↓reduceIte] at hrel ⊢
        rcases hrel with hrel | hnone
        · rcases hrel with ⟨r, hr, hk, ha, ht⟩
          rw [hr]
          obtain ⟨abiSpec, heq, honly, hstack, habi⟩ :=
            hok off (.atom id 0) 0 irSpec (by simp [effectiveCallTarget]) rfl ⟨r, hr, hk, ha, ht⟩ hP
          exact ⟨hndef, hmk _ irSpec abiSpec heq honly hstack
            (by simpa [LinkPlacement.callTargetAddend, LinkPlacement.callTarget] using habi)⟩
        · rw [hnone]
          have hid' : id = atom.id := beq_iff_eq.mp hid
          obtain ⟨abiSpec, heq, honly, hstack, habi⟩ :=
            hself off irSpec (by rw [hid']) hnone hP
          exact ⟨hndef, hmk _ irSpec abiSpec heq honly hstack habi⟩
      · rw [Bool.eq_false_iff.mpr hid] at hrel ⊢; simp only [Bool.false_eq_true, ↓reduceIte] at hrel ⊢
        obtain ⟨abiSpec, heq, honly, hstack, habi⟩ :=
          hok off (.atom id 0) 0 irSpec (by simp [effectiveCallTarget]) rfl hrel hP
        exact ⟨hndef, hmk _ irSpec abiSpec heq honly hstack
          (by simpa [LinkPlacement.callTargetAddend, LinkPlacement.callTarget] using habi)⟩
    | succ k =>
      dsimp only at hrel ⊢
      rcases hrel with ⟨r, hr, hk, hva, heff⟩
      rw [hr]
      obtain ⟨abiSpec, heq, honly, hstack, habi⟩ :=
        hok off r.target r.addend irSpec heff hva ⟨r, hr, hk, rfl, rfl⟩ hP
      exact ⟨hndef, hmk _ irSpec abiSpec heq honly hstack habi⟩
theorem calleeEntryOk_abi_atTarget {symId : SymId} {target : TargetRef} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} (hsig : symSigs[symId]? = some (target, argCount, retCount))
    (hok : ∀ off irSpec,
      (∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = 0 ∧ r.target = target) →
      P irSpec → ∃ abiSpec : AbiSpec,
        irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.callTarget atom.id off target) ctx abiSpec flavor)
    (hself : ∀ off irSpec, target = .atom atom.id 0 → relocSiteAt atom.relocs off = none →
      P irSpec → ∃ abiSpec : AbiSpec,
        irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hndef : pl.isUndefWeakTarget target = false := by first | rfl | decide)
    (hnotSret : sretSyms.contains symId = false := by decide)
    (hz : isZeroOffTarget target = true := by rfl) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_atTargetAddend hsig
    (fun off tgt addend irSpec heff hva hreloc hP => by
      obtain ⟨rfl, rfl⟩ := effectiveCallTarget_eq_of_zero heff hva hz
      obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok off irSpec hreloc hP
      exact ⟨abiSpec, h1, h2, h3, by simpa [LinkPlacement.callTargetAddend, LinkPlacement.callTarget] using habi⟩)
    hself harg hret hndef hnotSret
theorem calleeEntryOk_abi_target {symId : SymId} {target : TargetRef} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} (hsig : symSigs[symId]? = some (target, argCount, retCount))
    (hnoVen : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = target → pl.veneerAt atom.id r.offset = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.targetBase target) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hndef : pl.isUndefWeakTarget target = false := by first | rfl | decide)
    (hnotSret : sretSyms.contains symId = false := by decide)
    (hz : isZeroOffTarget target = true := by rfl) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_atTarget hsig
    (fun _ irSpec hreloc hP => by
      obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok irSpec hP
      exact ⟨abiSpec, h1, h2, h3, by rw [callTarget_eq_targetBase_of_noVeneers hnoVen hreloc]; exact habi⟩)
    (fun _ irSpec htgt _ hP => by
      obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok irSpec hP
      exact ⟨abiSpec, h1, h2, h3, by rw [htgt] at habi; simpa [LinkPlacement.targetBase] using habi⟩)
    harg hret hndef hnotSret hz
/-- Alternate-entry `.atom calleeId secOff` callee entry (for non-zero `.call26`/`.jump26` addends
    targeting offset `secOff` inside a merged multi-entry section atom). -/
theorem calleeEntryOk_abi_atom_off {symId : SymId} {calleeId : AtomId} {secOff : Nat}
    {argCount retCount : Nat} {P : IRCallSpec → Prop}
    (hsig : symSigs[symId]? = some (.atom calleeId secOff, argCount, retCount))
    (hnoVen : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) →
      effectiveCallTarget r.target r.addend = .atom calleeId secOff → pl.veneerAt atom.id r.offset = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧
      AbiCallOk onExit (pl.atomAddr calleeId + BitVec.ofNat 64 secOff) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hnotSret : sretSyms.contains symId = false := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_atTargetAddend hsig
    (fun _ _ _ irSpec heff hva hreloc hP => by
      obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok irSpec hP
      exact ⟨abiSpec, h1, h2, h3, by
        rw [callTargetAddend_eq_targetBase_of_noVeneers hnoVen heff hva hreloc]
        exact habi⟩)
    (fun _ irSpec htgt _ hP => by
      obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok irSpec hP
      cases htgt
      exact ⟨abiSpec, h1, h2, h3, by simpa using habi⟩)
    harg hret rfl hnotSret
theorem calleeEntryOk_abi {symId : SymId} {symName : String} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} (hsig : symSigs[symId]? = some (.sym symName false, argCount, retCount))
    (hnoVen : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = .sym symName false → pl.veneerAt atom.id r.offset = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.symAddr symName) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hnotSret : sretSyms.contains symId = false := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_target hsig hnoVen hok harg hret rfl hnotSret
theorem calleeEntryOk_abi_atom {symId : SymId} {calleeId : AtomId} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} (hsig : symSigs[symId]? = some (.atom calleeId 0, argCount, retCount))
    (hnoVen : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = .atom calleeId 0 → pl.veneerAt atom.id r.offset = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.atomAddr calleeId) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hnotSret : sretSyms.contains symId = false := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_target hsig hnoVen (fun irSpec hP => by
    obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok irSpec hP
    exact ⟨abiSpec, h1, h2, h3, by simpa [LinkPlacement.targetBase] using habi⟩) harg hret rfl hnotSret
/-- Direct self-recursive callee entry `(.atom atom.id 0, argCount, retCount)` (for `RelocExpect.selfCall`). -/
theorem calleeEntryOk_abi_self {symId : SymId} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} (hsig : symSigs[symId]? = some (.atom atom.id 0, argCount, retCount))
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec)
    (hnoVen : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = .atom atom.id 0 → pl.veneerAt atom.id r.offset = none :=
      by intro r hr _ _; simp at hr)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hnotSret : sretSyms.contains symId = false := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms :=
  calleeEntryOk_abi_atom hsig hnoVen hok harg hret hnotSret
/-- Offset-list-filtered variant of `calleeEntryOk_abi_target`: discharges relocation-site veneer
    absence against an explicit list `offs` of call/jump offsets (checking `atom.relocs` coverage
    via `by decide`). -/
theorem calleeEntryOk_abi_target_atOffsets {symId : SymId} {target : TargetRef}
    {argCount retCount : Nat} {P : IRCallSpec → Prop} (offs : List Nat)
    (hsig : symSigs[symId]? = some (target, argCount, retCount))
    (hnoVen : ∀ off ∈ offs, pl.veneerAt atom.id off = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.targetBase target) ctx abiSpec flavor)
    (hrelocs : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = target →
      r.offset ∈ offs := by decide)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hndef : pl.isUndefWeakTarget target = false := by first | rfl | decide)
    (hnotSret : sretSyms.contains symId = false := by decide)
    (hz : isZeroOffTarget target = true := by rfl) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_target hsig (fun r hr hkind htgt => hnoVen r.offset (hrelocs r hr hkind htgt))
    hok harg hret hndef hnotSret hz
/-- Offset-list-filtered variant of `calleeEntryOk_abi` for `.sym symName false` callees. -/
theorem calleeEntryOk_abi_atOffsets {symId : SymId} {symName : String}
    {argCount retCount : Nat} {P : IRCallSpec → Prop} (offs : List Nat)
    (hsig : symSigs[symId]? = some (.sym symName false, argCount, retCount))
    (hnoVen : ∀ off ∈ offs, pl.veneerAt atom.id off = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.symAddr symName) ctx abiSpec flavor)
    (hrelocs : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = .sym symName false →
      r.offset ∈ offs := by decide)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hnotSret : sretSyms.contains symId = false := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_target_atOffsets offs hsig hnoVen hok hrelocs harg hret rfl hnotSret
/-- Offset-list-filtered variant of `calleeEntryOk_abi_atom` for `.atom calleeId 0` callees. -/
theorem calleeEntryOk_abi_atom_atOffsets {symId : SymId} {calleeId : AtomId}
    {argCount retCount : Nat} {P : IRCallSpec → Prop} (offs : List Nat)
    (hsig : symSigs[symId]? = some (.atom calleeId 0, argCount, retCount))
    (hnoVen : ∀ off ∈ offs, pl.veneerAt atom.id off = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.atomAddr calleeId) ctx abiSpec flavor)
    (hrelocs : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = .atom calleeId 0 →
      r.offset ∈ offs := by decide)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hnotSret : sretSyms.contains symId = false := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_target_atOffsets offs hsig hnoVen
    (fun irSpec hP => by
      obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok irSpec hP
      exact ⟨abiSpec, h1, h2, h3, by simpa [LinkPlacement.targetBase] using habi⟩)
    hrelocs harg hret rfl hnotSret
private theorem calleePredAt_eq_some :
    ∀ {specs : List (IRCallSpec → Prop)} {i : SymId} {s : IRCallSpec}, calleePredAt specs i s → ∃ P, specs[i]? = some P ∧ P s
  | [], _, _, h => False.elim h | P :: _, 0, _, h => ⟨P, rfl, h⟩
  | _ :: rest, _ + 1, _, h => calleePredAt_eq_some (specs := rest) h
private theorem calleeEntryOk_call26 {symId : SymId} {P : IRCallSpec → Prop}
    (h : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor)
    {off : Nat} {sigTarget tgt : TargetRef} {addend : Int} {ac rc : Nat} {irSpec : IRCallSpec}
    (hP : P irSpec) (hsig : symSigs[symId]? = some (sigTarget, ac, rc))
    (heff : effectiveCallTarget tgt addend = sigTarget)
    (hva : validCallAddend tgt addend = true)
    (hreloc : ∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = addend ∧ r.target = tgt)
    (harg : ac ≤ 8) (hret : rc ≤ 2) :
    pl.isUndefWeakTarget tgt = false ∧
    ∃ abiSpec : AbiSpec, abiSpec.FrameX30 ∧ abiSpec.stackNeed ≤ maxCalleeStack ∧
      AbiCallOk onExit (pl.callTargetAddend atom.id off tgt addend) ctx abiSpec flavor ∧
      (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb ac argVals → irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
      (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb ac argVals → CalleeSavedPreservedFor flavor rb rb' →
        abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' rc)) := by
  cases sigTarget with
  | sym name weak =>
    obtain ⟨rfl, rfl⟩ := effectiveCallTarget_eq_of_zero heff hva rfl
    have hres := h off (.sym name weak) ac rc irSpec hP hsig hreloc harg hret
    simpa [LinkPlacement.callTargetAddend, LinkPlacement.callTarget] using hres
  | atom id secOff =>
    cases secOff with
    | zero =>
      obtain ⟨rfl, rfl⟩ := effectiveCallTarget_eq_of_zero heff hva rfl
      rcases hreloc with ⟨r, hr, hk, ha, ht⟩
      have harg_rel : (if id == atom.id then
            (∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = 0 ∧ r.target = .atom id 0) ∨
            relocSiteAt atom.relocs off = none
          else
            ∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = 0 ∧ r.target = .atom id 0) := by
        split
        · exact Or.inl ⟨r, hr, hk, ha, ht⟩
        · exact ⟨r, hr, hk, ha, ht⟩
      have hres := h off (.atom id 0) ac rc irSpec hP hsig harg_rel harg hret
      by_cases hid : (id == atom.id) = true
      · simp only [hid, ↓reduceIte, hr] at hres
        simpa [LinkPlacement.callTargetAddend, LinkPlacement.callTarget] using hres
      · simp only [Bool.eq_false_iff.mpr hid, Bool.false_eq_true, ↓reduceIte] at hres
        simpa [LinkPlacement.callTargetAddend, LinkPlacement.callTarget] using hres
    | succ k =>
      rcases hreloc with ⟨r, hr, hk, ha, ht⟩
      have harg_rel : ∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧
          validCallAddend r.target r.addend = true ∧ effectiveCallTarget r.target r.addend = .atom id (k + 1) :=
        ⟨r, hr, hk, by rwa [ht, ha], by rwa [ht, ha]⟩
      have hres := h off (.atom id (k + 1)) ac rc irSpec hP hsig harg_rel harg hret
      simp only [hr, ht, ha] at hres
      exact ⟨isUndefWeakTarget_of_effective heff hva hres.1, hres.2⟩
private theorem calleeEntryOk_selfCall {symId : SymId} {P : IRCallSpec → Prop}
    (h : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor)
    {off : Nat} {ac rc : Nat} {irSpec : IRCallSpec}
    (hP : P irSpec) (hsig : symSigs[symId]? = some (.atom atom.id 0, ac, rc))
    (hnone : relocSiteAt atom.relocs off = none)
    (harg : ac ≤ 8) (hret : rc ≤ 2) :
    ∃ abiSpec : AbiSpec, abiSpec.FrameX30 ∧ abiSpec.stackNeed ≤ maxCalleeStack ∧
      AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor ∧
      (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb ac argVals → irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
      (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb ac argVals → CalleeSavedPreservedFor flavor rb rb' →
        abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' rc)) := by
  have hid : (atom.id == atom.id) = true := beq_self_eq_true atom.id
  have hres := h off (.atom atom.id 0) ac rc irSpec hP hsig
    (by simp only [hid, ↓reduceIte]; exact Or.inr hnone) harg hret
  simp only [hid, ↓reduceIte, hnone] at hres
  exact hres.2
theorem calleeAbiEnv_ofList {specs : List (IRCallSpec → Prop)}
    (hall : ∀ i P, specs[i]? = some P → CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs i P sretSyms flavor) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs (calleeEnvOfList pl symSigs specs) sretSyms flavor :=
  ⟨fun off symId sigTgt tgt addend ac rc irSpec hcall hsig heff hva hreloc harg hret => by
    obtain ⟨P, hget, hP⟩ := calleePredAt_eq_some hcall
    exact calleeEntryOk_call26 (hall symId P hget) hP hsig heff hva hreloc harg hret,
   fun symId tgt _ _ hsig => by simp [calleeEnvOfList, symAddrOfSigs, hsig],
   fun off symId ac rc irSpec hcall hsig hnone harg hret => by
    obtain ⟨P, hget, hP⟩ := calleePredAt_eq_some hcall
    exact calleeEntryOk_selfCall (hall symId P hget) hP hsig hnone harg hret⟩
theorem calleeAbiEnv_ofListWithAddr {specs : List (IRCallSpec → Prop)}
    {addrSpecs : BitVec 64 → IRCallSpec → Prop}
    (hall : ∀ i P, specs[i]? = some P → CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs i P sretSyms flavor) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs
      (calleeEnvOfListWithAddr pl symSigs specs addrSpecs) sretSyms flavor :=
  ⟨fun off symId sigTgt tgt addend ac rc irSpec hcall hsig heff hva hreloc harg hret => by
    obtain ⟨P, hget, hP⟩ := calleePredAt_eq_some hcall
    exact calleeEntryOk_call26 (hall symId P hget) hP hsig heff hva hreloc harg hret,
   fun symId tgt _ _ hsig => by simp [calleeEnvOfListWithAddr, symAddrOfSigs, hsig],
   fun off symId ac rc irSpec hcall hsig hnone harg hret => by
    obtain ⟨P, hget, hP⟩ := calleePredAt_eq_some hcall
    exact calleeEntryOk_selfCall (hall symId P hget) hP hsig hnone harg hret⟩
/-- Discharge `CalleeAddrOk` for functions with no indirect callees. -/
theorem calleeAddrOk_empty : CalleeAddrOk onExit ctx maxCalleeStack (fun _ _ => False) flavor :=
  fun _ _ _ _ h => False.elim h
private theorem packArgsAux_none_of_len_ne :
    ∀ {n i : Nat} {rb : MachineRegs} {args : List Val},
      args.length ≠ n → packArgsAux rb i n args = none
  | 0, _, _, [], h => absurd rfl h
  | 0, _, _, _ :: _, _ => rfl
  | _ + 1, _, _, [], _ => rfl
  | n + 1, i, rb, .i64 v :: rest, h =>
      packArgsAux_none_of_len_ne (n := n) (i := i + 1)
        (rb := rb.writeReg64 (.gpr (BitVec.ofNat 5 i)) v) (by simpa using h)
  | _ + 1, _, _, .i32 _ :: _, _ => rfl
  | _ + 1, _, _, .v128 _ :: _, _ => rfl
  | _ + 1, _, _, .flags _ :: _, _ => rfl
private theorem abiCallPostAddr_entails_of_only {n r rc : Nat} {s : AbiSpec}
    (hr : r ≤ 2) (hrc : rc ≤ 2) (honly : OnlyArgsRets n r s)
    {rb rb' : MachineRegs} {args : List Val}
    (hargs : valsMatchCallArgs rb 0 n args) :
    s.post rb rb' ⊢ abiCallPostAddr s n r args (readCallRetVals rb' rc) := by
  have heq := valsMatchCallArgs_eq hargs
  subst heq
  have hbeq : ((readCallArgVals rb n).length == n) = true := by
    rw [show (readCallArgVals rb n).length = n by simp [readCallArgVals]]; exact beq_self_eq_true n
  unfold abiCallPostAddr
  rw [ite_eq_left hbeq]
  rw [← honly.post_eq rb rb']
  match r, rc with
  | 0, 0 | 0, 1 | 0, 2 => exact Entails.rfl
  | 1, 0 => exact sepExists_intro (fun r0 => s.post (regsOfArgs (readCallArgVals rb n)) { x0 := r0 }) rb'.x0
  | 1, 1 | 1, 2 => exact Entails.rfl
  | 2, 0 =>
    refine Entails.trans
      (sepExists_intro (fun r1 => s.post (regsOfArgs (readCallArgVals rb n)) { x0 := rb'.x0, x1 := r1 }) rb'.x1) ?_
    exact sepExists_intro (fun r0 => ∃ₛ r1, s.post (regsOfArgs (readCallArgVals rb n)) { x0 := r0, x1 := r1 }) rb'.x0
  | 2, 1 => exact sepExists_intro (fun r1 => s.post (regsOfArgs (readCallArgVals rb n)) { x0 := rb'.x0, x1 := r1 }) rb'.x1
  | 2, 2 => exact Entails.rfl
  | _ + 3, _ => omega
  | _, _ + 3 => omega
/-- Discharge `CalleeAddrOk` in 1 line from `abiCallSpecAddr` + `OnlyArgsRets` + `AbiCallOk`. -/
theorem calleeAddrOk_abi {addrSpecs : BitVec 64 → IRCallSpec → Prop}
    (hok : ∀ (target : BitVec 64) (irSpec : IRCallSpec),
      addrSpecs target irSpec →
      ∃ (argCount retCount : Nat) (abiSpec : AbiSpec),
        argCount ≤ 8 ∧ retCount ≤ 2 ∧
        irSpec = abiCallSpecAddr argCount retCount abiSpec ∧
        OnlyArgsRets argCount retCount abiSpec ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧
        AbiCallOk onExit target ctx abiSpec flavor) :
    CalleeAddrOk onExit ctx maxCalleeStack addrSpecs flavor := by
  intro target ac rc irSpec haddr _ hrc
  obtain ⟨n, r, abiSpec, hn8, hr2, rfl, honly, hstack, habi⟩ := hok target irSpec haddr
  refine ⟨abiSpec, honly.frameX30 hn8, hstack, habi, ?_, ?_⟩
  · intro rb argVals hargs
    by_cases heq : ac = n
    · subst heq; exact abiCallPre_entails_of_only honly hargs
    · have hlen : argVals.length ≠ n := by
        rw [valsMatchCallArgs_eq hargs]; simp [readCallArgVals, heq]
      change Option.elim (packArgsAux {} 0 n argVals) ⌜False⌝ abiSpec.pre ⊢ abiSpec.pre rb
      rw [packArgsAux_none_of_len_ne hlen]
      exact pure_elim False.elim
  · intro rb rb' argVals hargs _
    by_cases heq : ac = n
    · subst heq; exact abiCallPostAddr_entails_of_only hr2 hrc honly hargs
    · have hlen : (argVals.length == n) = false := by
        rw [valsMatchCallArgs_eq hargs]; simp [readCallArgVals, heq]
      change abiSpec.post rb rb' ⊢ abiCallPostAddr abiSpec n r argVals (readCallRetVals rb' rc)
      unfold abiCallPostAddr
      rw [hlen]
      exact pure_intro trivial
theorem calleeAbiEnv_empty :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs (calleeEnvEmpty pl symSigs) sretSyms flavor :=
  calleeAbiEnv_ofList fun _ _ h => by cases h
theorem calleeAbiEnv_1 {P0} (h0 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 0 P0 sretSyms flavor) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs (calleeEnvOfList pl symSigs [P0]) sretSyms flavor :=
  calleeAbiEnv_ofList fun i _ h => by match i with | 0 => cases h; exact h0 | _ + 1 => cases h
theorem calleeAbiEnv_2 {P0 P1} (h0 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 0 P0 sretSyms flavor)
    (h1 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 1 P1 sretSyms flavor) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs (calleeEnvOfList pl symSigs [P0, P1]) sretSyms flavor :=
  calleeAbiEnv_ofList fun i _ h => by match i with | 0 => cases h; exact h0 | 1 => cases h; exact h1 | _ + 2 => cases h
theorem calleeAbiEnv_3 {P0 P1 P2} (h0 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 0 P0 sretSyms flavor)
    (h1 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 1 P1 sretSyms flavor)
    (h2 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 2 P2 sretSyms flavor) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs (calleeEnvOfList pl symSigs [P0, P1, P2]) sretSyms flavor :=
  calleeAbiEnv_ofList fun i _ h => by
    match i with | 0 => cases h; exact h0 | 1 => cases h; exact h1 | 2 => cases h; exact h2 | _ + 3 => cases h
theorem calleeAbiEnv_4 {P0 P1 P2 P3} (h0 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 0 P0 sretSyms flavor)
    (h1 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 1 P1 sretSyms flavor)
    (h2 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 2 P2 sretSyms flavor)
    (h3 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 3 P3 sretSyms flavor) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs (calleeEnvOfList pl symSigs [P0, P1, P2, P3]) sretSyms flavor :=
  calleeAbiEnv_ofList fun i _ h => by
    match i with
    | 0 => cases h; exact h0 | 1 => cases h; exact h1 | 2 => cases h; exact h2 | 3 => cases h; exact h3 | _ + 4 => cases h
/-- Positional list of `CalleeEntryOk` obligations aligned 1-to-1 with `specs` starting at `base`. -/
@[expose] def CalleeEntriesOk (onExit : ProcessOutcome → Prop) (atom : CodeAtom) (pl : LinkPlacement)
    (ctx : SepProp) (maxCalleeStack : Nat) (symSigs : List (TargetRef × Nat × Nat))
    (sretSyms : List SymId) (flavor : AbiFlavor) (base : Nat) :
    List (IRCallSpec → Prop) → Prop
  | [] => True
  | P :: rest =>
      CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs base P sretSyms flavor ∧
      CalleeEntriesOk onExit atom pl ctx maxCalleeStack symSigs sretSyms flavor (base + 1) rest
theorem calleeEntriesOk_nil {base : Nat} :
    CalleeEntriesOk onExit atom pl ctx maxCalleeStack symSigs sretSyms flavor base [] := trivial
theorem calleeEntriesOk_cons {base : Nat} {P : IRCallSpec → Prop} {rest : List (IRCallSpec → Prop)}
    (h : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs base P sretSyms flavor)
    (hrest : CalleeEntriesOk onExit atom pl ctx maxCalleeStack symSigs sretSyms flavor (base + 1) rest) :
    CalleeEntriesOk onExit atom pl ctx maxCalleeStack symSigs sretSyms flavor base (P :: rest) :=
  ⟨h, hrest⟩
private theorem calleeEntriesOk_getElem? {specs : List (IRCallSpec → Prop)} :
    ∀ {base i : Nat} {P : IRCallSpec → Prop},
      CalleeEntriesOk onExit atom pl ctx maxCalleeStack symSigs sretSyms flavor base specs →
      specs[i]? = some P →
      CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs (base + i) P sretSyms flavor := by
  induction specs with
  | nil => intro _ _ _ _ h; cases h
  | cons Q rest ih =>
      intro base i P ⟨hQ, hrest⟩ hget
      cases i with
      | zero => cases hget; simpa using hQ
      | succ j =>
          have h := ih hrest hget
          rwa [show base + (j + 1) = (base + 1) + j by omega]
theorem calleeAbiEnv_ofEntries {specs : List (IRCallSpec → Prop)}
    (h : CalleeEntriesOk onExit atom pl ctx maxCalleeStack symSigs sretSyms flavor 0 specs) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs (calleeEnvOfList pl symSigs specs) sretSyms flavor :=
  calleeAbiEnv_ofList fun i P hget => by simpa using calleeEntriesOk_getElem? h hget
theorem calleeAbiEnvWithAddr_ofEntries {specs : List (IRCallSpec → Prop)}
    {addrSpecs : BitVec 64 → IRCallSpec → Prop}
    (h : CalleeEntriesOk onExit atom pl ctx maxCalleeStack symSigs sretSyms flavor 0 specs) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs
      (calleeEnvOfListWithAddr pl symSigs specs addrSpecs) sretSyms flavor :=
  calleeAbiEnv_ofListWithAddr fun i P hget => by simpa using calleeEntriesOk_getElem? h hget
theorem calleeAbiEnv_5 {P0 P1 P2 P3 P4}
    (h0 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 0 P0 sretSyms flavor)
    (h1 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 1 P1 sretSyms flavor)
    (h2 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 2 P2 sretSyms flavor)
    (h3 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 3 P3 sretSyms flavor)
    (h4 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 4 P4 sretSyms flavor) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs (calleeEnvOfList pl symSigs [P0, P1, P2, P3, P4]) sretSyms flavor :=
  calleeAbiEnv_ofEntries ⟨h0, h1, h2, h3, h4, trivial⟩
theorem calleeAbiEnv_6 {P0 P1 P2 P3 P4 P5}
    (h0 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 0 P0 sretSyms flavor)
    (h1 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 1 P1 sretSyms flavor)
    (h2 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 2 P2 sretSyms flavor)
    (h3 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 3 P3 sretSyms flavor)
    (h4 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 4 P4 sretSyms flavor)
    (h5 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 5 P5 sretSyms flavor) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs (calleeEnvOfList pl symSigs [P0, P1, P2, P3, P4, P5]) sretSyms flavor :=
  calleeAbiEnv_ofEntries ⟨h0, h1, h2, h3, h4, h5, trivial⟩
theorem calleeAbiEnv_7 {P0 P1 P2 P3 P4 P5 P6}
    (h0 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 0 P0 sretSyms flavor)
    (h1 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 1 P1 sretSyms flavor)
    (h2 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 2 P2 sretSyms flavor)
    (h3 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 3 P3 sretSyms flavor)
    (h4 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 4 P4 sretSyms flavor)
    (h5 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 5 P5 sretSyms flavor)
    (h6 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 6 P6 sretSyms flavor) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs (calleeEnvOfList pl symSigs [P0, P1, P2, P3, P4, P5, P6]) sretSyms flavor :=
  calleeAbiEnv_ofEntries ⟨h0, h1, h2, h3, h4, h5, h6, trivial⟩
theorem calleeAbiEnv_8 {P0 P1 P2 P3 P4 P5 P6 P7}
    (h0 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 0 P0 sretSyms flavor)
    (h1 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 1 P1 sretSyms flavor)
    (h2 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 2 P2 sretSyms flavor)
    (h3 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 3 P3 sretSyms flavor)
    (h4 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 4 P4 sretSyms flavor)
    (h5 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 5 P5 sretSyms flavor)
    (h6 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 6 P6 sretSyms flavor)
    (h7 : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs 7 P7 sretSyms flavor) :
    CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs (calleeEnvOfList pl symSigs [P0, P1, P2, P3, P4, P5, P6, P7]) sretSyms flavor :=
  calleeAbiEnv_ofEntries ⟨h0, h1, h2, h3, h4, h5, h6, h7, trivial⟩

/-- Tail-call-aware per-entry contract for `CalleeAbiEnvTail`: `.call26` / self-calls require
    `abiSpec.stackNeed ≤ maxCalleeStack`, while `.jump26` tail calls only require
    `abiSpec.stackNeed ≤ tailMaxCalleeStack` (= `frameSize + maxCalleeStack`). -/
@[expose] def CalleeEntryOkTail (onExit : ProcessOutcome → Prop) (atom : CodeAtom) (pl : LinkPlacement)
    (ctx : SepProp) (maxCalleeStack tailMaxCalleeStack : Nat) (symSigs : List (TargetRef × Nat × Nat))
    (symId : SymId) (P : IRCallSpec → Prop) (sretSyms : List SymId := [])
    (flavor : AbiFlavor := .sysv) : Prop :=
  (∀ (off : Nat) (sigTarget target : TargetRef) (addend : Int) (argCount retCount : Nat) (irSpec : IRCallSpec),
    P irSpec → symSigs[symId]? = some (sigTarget, argCount, retCount) →
    effectiveCallTarget target addend = sigTarget →
    validCallAddend target addend = true →
    (∃ r, relocSiteAt atom.relocs off = some r ∧ r.kind = .call26 ∧ r.addend = addend ∧ r.target = target) →
    argCount ≤ 8 → retCount ≤ 2 →
    pl.isUndefWeakTarget target = false ∧
    ∃ abiSpec : AbiSpec, abiSpec.FrameX30 ∧ abiSpec.stackNeed ≤ maxCalleeStack ∧
      AbiCallOk onExit (pl.callTargetAddend atom.id off target addend) ctx abiSpec flavor ∧
      (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
      (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → CalleeSavedPreservedFor flavor rb rb' →
        abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount))) ∧
  (∀ (off : Nat) (sigTarget target : TargetRef) (addend : Int) (argCount retCount : Nat) (irSpec : IRCallSpec),
    P irSpec → symSigs[symId]? = some (sigTarget, argCount, retCount) →
    effectiveCallTarget target addend = sigTarget →
    validCallAddend target addend = true →
    (∃ r, relocSiteAt atom.relocs off = some r ∧ r.kind = .jump26 ∧ r.addend = addend ∧ r.target = target) →
    argCount ≤ 8 → retCount ≤ 2 →
    pl.isUndefWeakTarget target = false ∧
    ∃ abiSpec : AbiSpec, abiSpec.FrameX30 ∧ abiSpec.stackNeed ≤ tailMaxCalleeStack ∧
      AbiCallOk onExit (pl.callTargetAddend atom.id off target addend) ctx abiSpec flavor ∧
      (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
      (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → CalleeSavedPreservedFor flavor rb rb' →
        abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount))) ∧
  (∀ (off : Nat) (argCount retCount : Nat) (irSpec : IRCallSpec),
    P irSpec → symSigs[symId]? = some (.atom atom.id 0, argCount, retCount) →
    relocSiteAt atom.relocs off = none →
    off % 4 = 0 → off + 4 ≤ atom.bytes.length →
    (∃ imm, Arm64.decode (word32OfBytesLE atom.bytes off) = some (.bl imm)) →
    argCount ≤ 8 → retCount ≤ 2 →
    ∃ abiSpec : AbiSpec, abiSpec.FrameX30 ∧ abiSpec.stackNeed ≤ maxCalleeStack ∧
      AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor ∧
      (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
      (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → CalleeSavedPreservedFor flavor rb rb' →
        abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount))) ∧
  (∀ (off : Nat) (argCount retCount : Nat) (irSpec : IRCallSpec),
    P irSpec → symSigs[symId]? = some (.atom atom.id 0, argCount, retCount) →
    relocSiteAt atom.relocs off = none →
    argCount ≤ 8 → retCount ≤ 2 →
    ∃ abiSpec : AbiSpec, abiSpec.FrameX30 ∧ abiSpec.stackNeed ≤ tailMaxCalleeStack ∧
      AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor ∧
      (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
      (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → CalleeSavedPreservedFor flavor rb rb' →
        abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount)))

/-- Lift any uniform `CalleeEntryOk` into `CalleeEntryOkTail` when `maxCalleeStack ≤ tailMaxCalleeStack`. -/
theorem CalleeEntryOk.toTail {symId : SymId} {P : IRCallSpec → Prop} {tailMaxCalleeStack : Nat}
    (hle : maxCalleeStack ≤ tailMaxCalleeStack)
    (h : CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor) :
    CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs symId P sretSyms flavor :=
  ⟨fun _ _ _ _ _ _ _ hP hsig heff hva hrel harg hret => by
     rcases hrel with ⟨r, hr, hk, ha, ht⟩
     exact calleeEntryOk_call26 h hP hsig heff hva ⟨r, hr, Or.inl hk, ha, ht⟩ harg hret,
   fun _ _ _ _ _ _ _ hP hsig heff hva hrel harg hret => by
     rcases hrel with ⟨r, hr, hk, ha, ht⟩
     obtain ⟨hndef, abiSpec, hx30, hneed, hok, hpre, hpost⟩ :=
       calleeEntryOk_call26 h hP hsig heff hva ⟨r, hr, Or.inr hk, ha, ht⟩ harg hret
     exact ⟨hndef, abiSpec, hx30, Nat.le_trans hneed hle, hok, hpre, hpost⟩,
   fun _ _ _ _ hP hsig hnone _ _ _ harg hret =>
     calleeEntryOk_selfCall h hP hsig hnone harg hret,
   fun _ _ _ _ hP hsig hnone harg hret => by
     obtain ⟨abiSpec, hx30, hneed, hok, hpre, hpost⟩ :=
       calleeEntryOk_selfCall h hP hsig hnone harg hret
     exact ⟨abiSpec, hx30, Nat.le_trans hneed hle, hok, hpre, hpost⟩⟩

/-- Data-symbol entry for `CalleeAbiEnvTail`. -/
theorem calleeEntryOkTail_data {symId : SymId} {tailMaxCalleeStack : Nat} :
    CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs symId (fun _ => False) sretSyms flavor :=
  ⟨fun _ _ _ _ _ _ _ h => False.elim h, fun _ _ _ _ _ _ _ h => False.elim h,
   fun _ _ _ _ h => False.elim h, fun _ _ _ _ h => False.elim h⟩

/-- Tail-only `.jump26` callee entry (never invoked via `.call26`): only requires
    `abiSpec.stackNeed ≤ tailMaxCalleeStack` (`frameSize + maxCalleeStack`). -/
theorem calleeEntryOkTail_abi_target {symId : SymId} {target : TargetRef} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} {tailMaxCalleeStack : Nat}
    (hsig : symSigs[symId]? = some (target, argCount, retCount))
    (hnoCall26 : ∀ r ∈ atom.relocs, r.target = target → r.kind ≠ .call26 := by decide)
    (hnoSelf : target ≠ .atom atom.id 0 := by decide)
    (hnoVen : ∀ r ∈ atom.relocs, r.kind = .jump26 → r.target = target → pl.veneerAt atom.id r.offset = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ tailMaxCalleeStack ∧ AbiCallOk onExit (pl.targetBase target) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hndef : pl.isUndefWeakTarget target = false := by first | rfl | decide)
    (hnotSret : sretSyms.contains symId = false := by decide)
    (hz : isZeroOffTarget target = true := by rfl) :
    CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs symId P sretSyms flavor := by
  refine ⟨fun off stgt tgt addend ac rc irSpec _ hsig' heff hva hrel _ _ => ?_,
    fun off stgt tgt addend ac rc irSpec hP hsig' heff hva hrel _ _ => ?_,
    fun _ _ _ _ _ hsig' _ _ _ _ _ _ => ?_,
    fun _ _ _ _ _ hsig' _ _ _ => ?_⟩
  · rw [hsig] at hsig'; simp only [Option.some.injEq, Prod.mk.injEq] at hsig'; rcases hsig' with ⟨rfl, rfl, rfl⟩
    obtain ⟨rfl, rfl⟩ := effectiveCallTarget_eq_of_zero heff hva hz
    rcases hrel with ⟨r, hr, hk, _, ht⟩
    exact False.elim (hnoCall26 r (List.mem_of_find?_eq_some hr) ht hk)
  · rw [hsig] at hsig'; simp only [Option.some.injEq, Prod.mk.injEq] at hsig'; rcases hsig' with ⟨rfl, rfl, rfl⟩
    obtain ⟨ht_eq, rfl⟩ := effectiveCallTarget_eq_of_zero heff hva hz
    subst tgt
    obtain ⟨abiSpec, rfl, honly, hstack, habi⟩ := hok irSpec hP
    rcases hrel with ⟨r, hr, hk, _, ht⟩
    have hoff : r.offset = off := by simpa [beq_iff_eq] using List.find?_some hr
    have hct : pl.callTargetAddend atom.id off target 0 = pl.targetBase target := by
      rw [← hoff]; simp [LinkPlacement.callTargetAddend, LinkPlacement.resolveTarget,
        hnoVen r (List.mem_of_find?_eq_some hr) hk ht]
    refine ⟨hndef, abiSpec, honly.frameX30 harg, hstack, by rwa [hct],
      fun _ _ h => abiCallPre_entails_of_only honly (by rw [valsMatchCallArgsBy, hnotSret] at h; exact h),
      fun _ _ _ h _ => abiCallPost_entails_of_only hret honly (by rw [valsMatchCallArgsBy, hnotSret] at h; exact h)⟩
  · rw [hsig] at hsig'; simp only [Option.some.injEq, Prod.mk.injEq] at hsig'
    exact False.elim (hnoSelf hsig'.1)
  · rw [hsig] at hsig'; simp only [Option.some.injEq, Prod.mk.injEq] at hsig'
    exact False.elim (hnoSelf hsig'.1)

/-- Tail-only `.jump26` `.sym` callee entry (e.g. a tail-called helper), charging `stackNeed ≤ tailMaxCalleeStack`. -/
theorem calleeEntryOkTail_abi {symId : SymId} {symName : String} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} {tailMaxCalleeStack : Nat}
    (hsig : symSigs[symId]? = some (.sym symName false, argCount, retCount))
    (hnoVen : ∀ r ∈ atom.relocs, r.kind = .jump26 → r.target = .sym symName false → pl.veneerAt atom.id r.offset = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ tailMaxCalleeStack ∧ AbiCallOk onExit (pl.symAddr symName) ctx abiSpec flavor)
    (hnoCall26 : ∀ r ∈ atom.relocs, r.target = .sym symName false → r.kind ≠ .call26 := by decide)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hnotSret : sretSyms.contains symId = false := by decide) :
    CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOkTail_abi_target hsig hnoCall26 (by intro h; cases h) hnoVen hok harg hret rfl hnotSret

/-- Tail-only `.jump26` `.atom` callee entry, charging `stackNeed ≤ tailMaxCalleeStack`. -/
theorem calleeEntryOkTail_abi_atom {symId : SymId} {calleeId : AtomId} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} {tailMaxCalleeStack : Nat}
    (hsig : symSigs[symId]? = some (.atom calleeId 0, argCount, retCount))
    (hnoVen : ∀ r ∈ atom.relocs, r.kind = .jump26 → r.target = .atom calleeId 0 → pl.veneerAt atom.id r.offset = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ tailMaxCalleeStack ∧ AbiCallOk onExit (pl.atomAddr calleeId) ctx abiSpec flavor)
    (hnoCall26 : ∀ r ∈ atom.relocs, r.target = .atom calleeId 0 → r.kind ≠ .call26 := by decide)
    (hnoSelf : TargetRef.atom calleeId 0 ≠ .atom atom.id 0 := by decide)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hnotSret : sretSyms.contains symId = false := by decide) :
    CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOkTail_abi_target hsig hnoCall26 hnoSelf hnoVen (fun irSpec hP => by
    obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok irSpec hP
    exact ⟨abiSpec, h1, h2, h3, by simpa [LinkPlacement.targetBase] using habi⟩) harg hret rfl hnotSret

/-- Check that `atom` has no unrelocated `bl` instruction (so `.selfCall` cannot occur). -/
@[expose] def atomHasNoSelfBl (atom : CodeAtom) : Bool :=
  (List.range (atom.bytes.length / 4)).all fun i =>
    let off := i * 4
    (relocSiteAt atom.relocs off).isSome ||
    match Arm64.decode (word32OfBytesLE atom.bytes off) with
    | some (.bl _) => false
    | _ => true

private theorem atomHasNoSelfBl_elim {atom : CodeAtom} (h : atomHasNoSelfBl atom = true)
    {off : Nat} (hnone : relocSiteAt atom.relocs off = none)
    (halign : off % 4 = 0) (hbound : off + 4 ≤ atom.bytes.length)
    {imm : BitVec 64} (hdec : Arm64.decode (word32OfBytesLE atom.bytes off) = some (.bl imm)) :
    False := by
  have hi : off / 4 < atom.bytes.length / 4 := by omega
  have hmem : off / 4 ∈ List.range (atom.bytes.length / 4) := List.mem_range.mpr hi
  have hall := List.all_eq_true.mp h (off / 4) hmem
  have hmul : off / 4 * 4 = off := by omega
  simp only [hmul, hnone, Option.isSome_none, Bool.false_or, hdec] at hall
  cases hall

/-- Tail-only self-recursive `.selfTailCall` (`b 0`, no ELF relocation) callee entry,
    charging `stackNeed ≤ tailMaxCalleeStack` (`frameSize + maxCalleeStack`). -/
theorem calleeEntryOkTail_abi_self {symId : SymId} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} {tailMaxCalleeStack : Nat}
    (hsig : symSigs[symId]? = some (.atom atom.id 0, argCount, retCount))
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpec argCount retCount abiSpec ∧ OnlyArgsRets argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ tailMaxCalleeStack ∧ AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor)
    (hnoReloc : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) →
      effectiveCallTarget r.target r.addend ≠ .atom atom.id 0 := by decide)
    (hnoBl : atomHasNoSelfBl atom = true := by decide)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hnotSret : sretSyms.contains symId = false := by decide) :
    CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs symId P sretSyms flavor := by
  refine ⟨fun off stgt tgt addend ac rc irSpec _ hsig' heff _ hrel _ _ => ?_,
    fun off stgt tgt addend ac rc irSpec _ hsig' heff _ hrel _ _ => ?_,
    fun off ac rc irSpec _ _ hnone halign hbound hbl _ _ => ?_,
    fun off ac rc irSpec hP hsig' _ _ _ => ?_⟩
  · rw [hsig] at hsig'; simp only [Option.some.injEq, Prod.mk.injEq] at hsig'; rcases hsig' with ⟨rfl, rfl, rfl⟩
    rcases hrel with ⟨r, hr, hk, rfl, rfl⟩
    exact False.elim (hnoReloc r (List.mem_of_find?_eq_some hr) (Or.inl hk) heff)
  · rw [hsig] at hsig'; simp only [Option.some.injEq, Prod.mk.injEq] at hsig'; rcases hsig' with ⟨rfl, rfl, rfl⟩
    rcases hrel with ⟨r, hr, hk, rfl, rfl⟩
    exact False.elim (hnoReloc r (List.mem_of_find?_eq_some hr) (Or.inr hk) heff)
  · rcases hbl with ⟨imm, hdec⟩
    exact False.elim (atomHasNoSelfBl_elim hnoBl hnone halign hbound hdec)
  · rw [hsig] at hsig'; simp only [Option.some.injEq, Prod.mk.injEq] at hsig'; rcases hsig' with ⟨_, rfl, rfl⟩
    obtain ⟨abiSpec, rfl, honly, hstack, habi⟩ := hok irSpec hP
    exact ⟨abiSpec, honly.frameX30 harg, hstack, habi,
      fun _ _ h => abiCallPre_entails_of_only honly (by rw [valsMatchCallArgsBy, hnotSret] at h; exact h),
      fun _ _ _ h _ => abiCallPost_entails_of_only hret honly (by rw [valsMatchCallArgsBy, hnotSret] at h; exact h)⟩

theorem calleeAbiEnvTail_ofList {specs : List (IRCallSpec → Prop)} {tailMaxCalleeStack : Nat}
    (hall : ∀ i P, specs[i]? = some P →
      CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs i P sretSyms flavor) :
    CalleeAbiEnvTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs
      (calleeEnvOfList pl symSigs specs) sretSyms flavor :=
  ⟨fun off symId sigTgt tgt addend ac rc irSpec hcall hsig heff hva hrel harg hret => by
     obtain ⟨P, hget, hP⟩ := calleePredAt_eq_some hcall
     exact (hall symId P hget).1 off sigTgt tgt addend ac rc irSpec hP hsig heff hva hrel harg hret,
   fun off symId sigTgt tgt addend ac rc irSpec hcall hsig heff hva hrel harg hret => by
     obtain ⟨P, hget, hP⟩ := calleePredAt_eq_some hcall
     exact (hall symId P hget).2.1 off sigTgt tgt addend ac rc irSpec hP hsig heff hva hrel harg hret,
   fun symId tgt _ _ hsig => by simp [calleeEnvOfList, symAddrOfSigs, hsig],
   fun off symId ac rc irSpec hcall hsig hnone halign hbound hbl harg hret => by
     obtain ⟨P, hget, hP⟩ := calleePredAt_eq_some hcall
     exact (hall symId P hget).2.2.1 off ac rc irSpec hP hsig hnone halign hbound hbl harg hret,
   fun off symId ac rc irSpec hcall hsig hnone harg hret => by
     obtain ⟨P, hget, hP⟩ := calleePredAt_eq_some hcall
     exact (hall symId P hget).2.2.2 off ac rc irSpec hP hsig hnone harg hret⟩

theorem calleeAbiEnvTail_1 {P0} {tailMaxCalleeStack : Nat}
    (h0 : CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs 0 P0 sretSyms flavor) :
    CalleeAbiEnvTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs
      (calleeEnvOfList pl symSigs [P0]) sretSyms flavor :=
  calleeAbiEnvTail_ofList fun i _ h => by match i with | 0 => cases h; exact h0 | _ + 1 => cases h

theorem calleeAbiEnvTail_2 {P0 P1} {tailMaxCalleeStack : Nat}
    (h0 : CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs 0 P0 sretSyms flavor)
    (h1 : CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs 1 P1 sretSyms flavor) :
    CalleeAbiEnvTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs
      (calleeEnvOfList pl symSigs [P0, P1]) sretSyms flavor :=
  calleeAbiEnvTail_ofList fun i _ h => by match i with | 0 => cases h; exact h0 | 1 => cases h; exact h1 | _ + 2 => cases h

theorem calleeAbiEnvTail_3 {P0 P1 P2} {tailMaxCalleeStack : Nat}
    (h0 : CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs 0 P0 sretSyms flavor)
    (h1 : CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs 1 P1 sretSyms flavor)
    (h2 : CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs 2 P2 sretSyms flavor) :
    CalleeAbiEnvTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs
      (calleeEnvOfList pl symSigs [P0, P1, P2]) sretSyms flavor :=
  calleeAbiEnvTail_ofList fun i _ h => by
    match i with | 0 => cases h; exact h0 | 1 => cases h; exact h1 | 2 => cases h; exact h2 | _ + 3 => cases h

theorem calleeAbiEnvTail_4 {P0 P1 P2 P3} {tailMaxCalleeStack : Nat}
    (h0 : CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs 0 P0 sretSyms flavor)
    (h1 : CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs 1 P1 sretSyms flavor)
    (h2 : CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs 2 P2 sretSyms flavor)
    (h3 : CalleeEntryOkTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs 3 P3 sretSyms flavor) :
    CalleeAbiEnvTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs
      (calleeEnvOfList pl symSigs [P0, P1, P2, P3]) sretSyms flavor :=
  calleeAbiEnvTail_ofList fun i _ h => by
    match i with
    | 0 => cases h; exact h0 | 1 => cases h; exact h1 | 2 => cases h; exact h2 | 3 => cases h; exact h3 | _ + 4 => cases h
end CalleeBuilders

/-- Build a `CalleeAbiEnv` for an arbitrary-length `calleeEnvOfList` from positional
    `CalleeEntryOk` witnesses `[h0, h1, ...]` without writing manual `match i`. -/
syntax "callee_abi_env" "[" term,* "]" : term
/-- Build a `CalleeAbiEnv` for an arbitrary-length `calleeEnvOfListWithAddr` from positional
    `CalleeEntryOk` witnesses `[h0, h1, ...]`. -/
syntax "callee_abi_env_with_addr" "[" term,* "]" : term

macro_rules
  | `(callee_abi_env [$hs:term,*]) => do
      let chain ← hs.getElems.toList.foldrM
        (fun h acc => `(VDec.Lift.calleeEntriesOk_cons $h $acc))
        (← `(VDec.Lift.calleeEntriesOk_nil))
      `(VDec.Lift.calleeAbiEnv_ofEntries $chain)
  | `(callee_abi_env_with_addr [$hs:term,*]) => do
      let chain ← hs.getElems.toList.foldrM
        (fun h acc => `(VDec.Lift.calleeEntriesOk_cons $h $acc))
        (← `(VDec.Lift.calleeEntriesOk_nil))
      `(VDec.Lift.calleeAbiEnvWithAddr_ofEntries $chain)

/-! ## 4. `IRFnOk` Entry Unpackers & End-to-End `liftFnAtom_abi_sound` -/

private theorem packArgsAux_eq_some :
    ∀ {n : Nat} {rb : MachineRegs} {i : Nat} {args : List Val} {rb' : MachineRegs},
      packArgsAux rb i n args = some rb' → args.length = n ∧ ∀ v ∈ args, ∃ x : BitVec 64, v = .i64 x
  | 0, _, _, [], _, _ => ⟨rfl, by simp⟩
  | 0, _, _, _ :: _, _, h | _ + 1, _, _, [], _, h => by cases h
  | n + 1, rb, i, .i64 x :: rest, _, h => by
      obtain ⟨hl, hall⟩ := packArgsAux_eq_some (n := n) (rb := rb.writeReg64 (.gpr (BitVec.ofNat 5 i)) x)
        (i := i + 1) (args := rest) h
      exact ⟨by simp [hl], fun v hv => by rcases List.mem_cons.mp hv with rfl | hm; exact ⟨x, rfl⟩; exact hall v hm⟩
  | _ + 1, _, _, .i32 _ :: _, _, h | _ + 1, _, _, .v128 _ :: _, _, h | _ + 1, _, _, .flags _ :: _, _, h => by cases h

/-- `IRFnOkAlloca` variant whose precondition also supplies a persistent ambient context `ctx`
    (duplicated into the `LowIR` precondition via `abiCallOk_conseq_ctx`). -/
abbrev IRFnOkAllocaCtx (ctx : SepProp) (fn : IRFn) (callees : CalleeEnv) (spec : IRCallSpec) : Prop :=
  IRFnOkAlloca fn callees { pre := fun args => ctx ∗ spec.pre args, post := spec.post }

section EntryUnpack
variable {fn : IRFn} {callees : CalleeEnv} {s : AbiSpec} {retCount : Nat}

private theorem irFnOkWith_abi_general {inv : (AllocaId → BitVec 64) → Prop} {argCount : Nat}
    (h : ∀ ab (args : List Val), inv ab → args.length = argCount → (∀ v ∈ args, ∃ x : BitVec 64, v = .i64 x) →
      IRReaches fn callees ab (fun rv => abiCallPost s args retCount rv ∗ allocasUninit ab fn.allocas 0)
        fn.entry args (abiCallPre s argCount args ∗ allocasUninit ab fn.allocas 0)
        (tailPost := match fn.allocas with
          | [] => fun rv => abiCallPost s args retCount rv ∗ allocasUninit ab [] 0
          | _ => abiCallPost s args retCount)) :
    IRFnOkWith inv fn callees (abiCallSpec argCount retCount s) := fun ab args hinv => by
  cases hp : packArgsAux {} 0 argCount args with
  | none =>
    change IRReaches fn callees ab _ fn.entry args
      (Option.elim (packArgsAux {} 0 argCount args) ⌜False⌝ s.pre ∗ _) _
    rw [hp]; exact IRReaches.pure_left False.elim
  | some _ => obtain ⟨hl, hall⟩ := packArgsAux_eq_some hp; exact h ab args hinv hl hall

private theorem irFnOk_abi_general {argCount : Nat}
    (h : ∀ ab (args : List Val), args.length = argCount → (∀ v ∈ args, ∃ x : BitVec 64, v = .i64 x) →
      IRReaches fn callees ab (fun rv => abiCallPost s args retCount rv ∗ allocasUninit ab fn.allocas 0)
        fn.entry args (abiCallPre s argCount args ∗ allocasUninit ab fn.allocas 0)
        (tailPost := match fn.allocas with
          | [] => fun rv => abiCallPost s args retCount rv ∗ allocasUninit ab [] 0
          | _ => abiCallPost s args retCount)) :
    IRFnOk fn callees (abiCallSpec argCount retCount s) := fun ab args =>
  irFnOkWith_abi_general (inv := fun _ => True) (fun ab args _ hl hall => h ab args hl hall) ab args trivial

theorem irFnOk_abi0 (h : ∀ ab, IRReaches fn callees ab (fun rv => abiCallPost s [] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [] (s.pre {} ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [] retCount)) :
    IRFnOk fn callees (abiCallSpec 0 retCount s) :=
  irFnOk_abi_general fun ab args hl _ => by cases args with | nil => exact h ab | cons _ _ => simp at hl
theorem irFnOk_abi1 (h : ∀ ab a0, IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0] (s.pre { x0 := a0 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0] retCount)) :
    IRFnOk fn callees (abiCallSpec 1 retCount s) :=
  irFnOk_abi_general fun ab args hl ha => by
    rcases args with _ | ⟨v0, _ | _⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); exact h ab a0
theorem irFnOk_abi2 (h : ∀ ab a0 a1, IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1] (s.pre { x0 := a0, x1 := a1 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1] retCount)) :
    IRFnOk fn callees (abiCallSpec 2 retCount s) :=
  irFnOk_abi_general fun ab args hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | _⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); exact h ab a0 a1
theorem irFnOk_abi3 (h : ∀ ab a0 a1 a2, IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2] (s.pre { x0 := a0, x1 := a1, x2 := a2 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount)) :
    IRFnOk fn callees (abiCallSpec 3 retCount s) :=
  irFnOk_abi_general fun ab args hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | _⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); exact h ab a0 a1 a2
theorem irFnOk_abi4 (h : ∀ ab a0 a1 a2 a3, IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount)) :
    IRFnOk fn callees (abiCallSpec 4 retCount s) :=
  irFnOk_abi_general fun ab args hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | _⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); exact h ab a0 a1 a2 a3
theorem irFnOk_abi5 (h : ∀ ab a0 a1 a2 a3 a4, IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount)) :
    IRFnOk fn callees (abiCallSpec 5 retCount s) :=
  irFnOk_abi_general fun ab args hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | _⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); exact h ab a0 a1 a2 a3 a4
theorem irFnOk_abi6 (h : ∀ ab a0 a1 a2 a3 a4 a5, IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount)) :
    IRFnOk fn callees (abiCallSpec 6 retCount s) :=
  irFnOk_abi_general fun ab args hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | _⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); exact h ab a0 a1 a2 a3 a4 a5
theorem irFnOk_abi7 (h : ∀ ab a0 a1 a2 a3 a4 a5 a6, IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount)) :
    IRFnOk fn callees (abiCallSpec 7 retCount s) :=
  irFnOk_abi_general fun ab args hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | _⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp)
    obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp)
    obtain ⟨a6, rfl⟩ := ha v6 (by simp); exact h ab a0 a1 a2 a3 a4 a5 a6
theorem irFnOk_abi8 (h : ∀ ab a0 a1 a2 a3 a4 a5 a6 a7, IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount)) :
    IRFnOk fn callees (abiCallSpec 8 retCount s) :=
  irFnOk_abi_general fun ab args hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | ⟨v7, _ | _⟩⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp)
    obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp)
    obtain ⟨a6, rfl⟩ := ha v6 (by simp); obtain ⟨a7, rfl⟩ := ha v7 (by simp); exact h ab a0 a1 a2 a3 a4 a5 a6 a7

theorem irFnOkAlloca_abi0 (h : ∀ ab, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [] (s.pre {} ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpec 0 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl _ => by cases args with | nil => exact h ab hab | cons _ _ => simp at hl
theorem irFnOkAlloca_abi1 (h : ∀ ab a0, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0] (s.pre { x0 := a0 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpec 1 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | _⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); exact h ab a0 hab
theorem irFnOkAlloca_abi2 (h : ∀ ab a0 a1, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1] (s.pre { x0 := a0, x1 := a1 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpec 2 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | _⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); exact h ab a0 a1 hab
theorem irFnOkAlloca_abi3 (h : ∀ ab a0 a1 a2, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2] (s.pre { x0 := a0, x1 := a1, x2 := a2 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpec 3 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | _⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); exact h ab a0 a1 a2 hab
theorem irFnOkAlloca_abi4 (h : ∀ ab a0 a1 a2 a3, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpec 4 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | _⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); exact h ab a0 a1 a2 a3 hab
theorem irFnOkAlloca_abi5 (h : ∀ ab a0 a1 a2 a3 a4, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpec 5 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | _⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); exact h ab a0 a1 a2 a3 a4 hab
theorem irFnOkAlloca_abi6 (h : ∀ ab a0 a1 a2 a3 a4 a5, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpec 6 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | _⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); exact h ab a0 a1 a2 a3 a4 a5 hab
theorem irFnOkAlloca_abi7 (h : ∀ ab a0 a1 a2 a3 a4 a5 a6, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpec 7 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | _⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp)
    obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp)
    obtain ⟨a6, rfl⟩ := ha v6 (by simp); exact h ab a0 a1 a2 a3 a4 a5 a6 hab
theorem irFnOkAlloca_abi8 (h : ∀ ab a0 a1 a2 a3 a4 a5 a6 a7, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpec 8 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | ⟨v7, _ | _⟩⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp)
    obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp)
    obtain ⟨a6, rfl⟩ := ha v6 (by simp); obtain ⟨a7, rfl⟩ := ha v7 (by simp); exact h ab a0 a1 a2 a3 a4 a5 a6 a7 hab

private theorem irFnOkAllocaCtx_abi_general {ctx : SepProp} {argCount : Nat}
    (h : ∀ ab (args : List Val), AllocaBaseOk fn.allocas ab →
      args.length = argCount → (∀ v ∈ args, ∃ x : BitVec 64, v = .i64 x) →
      IRReaches fn callees ab (fun rv => abiCallPost s args retCount rv ∗ allocasUninit ab fn.allocas 0)
        fn.entry args (ctx ∗ abiCallPre s argCount args ∗ allocasUninit ab fn.allocas 0)
        (tailPost := match fn.allocas with
          | [] => fun rv => abiCallPost s args retCount rv ∗ allocasUninit ab [] 0
          | _ => abiCallPost s args retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpec argCount retCount s) := fun ab args hab => by
  cases hp : packArgsAux {} 0 argCount args with
  | none =>
    change IRReaches fn callees ab _ fn.entry args
      ((ctx ∗ Option.elim (packArgsAux {} 0 argCount args) ⌜False⌝ s.pre) ∗ allocasUninit ab fn.allocas 0) _
    rw [hp]
    change IRReaches fn callees ab _ fn.entry args ((ctx ∗ ⌜False⌝) ∗ allocasUninit ab fn.allocas 0) _
    exact IRReaches.conseq (Entails.of_eq (by sep_perm))
      (IRReaches.pure_left (P := ctx ∗ allocasUninit ab fn.allocas 0) False.elim)
  | some _ =>
    obtain ⟨hl, hall⟩ := packArgsAux_eq_some hp
    change IRReaches fn callees ab _ fn.entry args ((ctx ∗ abiCallPre s argCount args) ∗ allocasUninit ab fn.allocas 0) _
    exact IRReaches.conseq (Entails.of_eq (by sep_perm)) (h ab args hab hl hall)

theorem irFnOkAllocaCtx_abi0 {ctx : SepProp} (h : ∀ ab, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [] (ctx ∗ s.pre {} ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpec 0 retCount s) :=
  irFnOkAllocaCtx_abi_general fun ab args hab hl _ => by cases args with | nil => exact h ab hab | cons _ _ => simp at hl
theorem irFnOkAllocaCtx_abi1 {ctx : SepProp} (h : ∀ ab a0, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0] (ctx ∗ s.pre { x0 := a0 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpec 1 retCount s) :=
  irFnOkAllocaCtx_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | _⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); exact h ab a0 hab
theorem irFnOkAllocaCtx_abi2 {ctx : SepProp} (h : ∀ ab a0 a1, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1] (ctx ∗ s.pre { x0 := a0, x1 := a1 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpec 2 retCount s) :=
  irFnOkAllocaCtx_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | _⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); exact h ab a0 a1 hab
theorem irFnOkAllocaCtx_abi3 {ctx : SepProp} (h : ∀ ab a0 a1 a2, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2] (ctx ∗ s.pre { x0 := a0, x1 := a1, x2 := a2 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpec 3 retCount s) :=
  irFnOkAllocaCtx_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | _⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); exact h ab a0 a1 a2 hab
theorem irFnOkAllocaCtx_abi4 {ctx : SepProp} (h : ∀ ab a0 a1 a2 a3, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3] (ctx ∗ s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpec 4 retCount s) :=
  irFnOkAllocaCtx_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | _⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); exact h ab a0 a1 a2 a3 hab
theorem irFnOkAllocaCtx_abi5 {ctx : SepProp} (h : ∀ ab a0 a1 a2 a3 a4, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] (ctx ∗ s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpec 5 retCount s) :=
  irFnOkAllocaCtx_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | _⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); exact h ab a0 a1 a2 a3 a4 hab
theorem irFnOkAllocaCtx_abi6 {ctx : SepProp} (h : ∀ ab a0 a1 a2 a3 a4 a5, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] (ctx ∗ s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpec 6 retCount s) :=
  irFnOkAllocaCtx_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | _⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); exact h ab a0 a1 a2 a3 a4 a5 hab
theorem irFnOkAllocaCtx_abi7 {ctx : SepProp} (h : ∀ ab a0 a1 a2 a3 a4 a5 a6, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] (ctx ∗ s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpec 7 retCount s) :=
  irFnOkAllocaCtx_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | _⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp)
    obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp)
    obtain ⟨a6, rfl⟩ := ha v6 (by simp); exact h ab a0 a1 a2 a3 a4 a5 a6 hab
theorem irFnOkAllocaCtx_abi8 {ctx : SepProp} (h : ∀ ab a0 a1 a2 a3 a4 a5 a6 a7, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] (ctx ∗ s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpec 8 retCount s) :=
  irFnOkAllocaCtx_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | ⟨v7, _ | _⟩⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp)
    obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp)
    obtain ⟨a6, rfl⟩ := ha v6 (by simp); obtain ⟨a7, rfl⟩ := ha v7 (by simp); exact h ab a0 a1 a2 a3 a4 a5 a6 a7 hab
end EntryUnpack

/-- Drop the trivial `allocasUninit ab [] 0 = emp` factor when `fn.allocas = []`. -/
theorem irReaches_noAllocas {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {post : List Val → SepProp} {bid : BlockId} {args : List Val} {P : SepProp}
    (hno : fn.allocas = [] := by rfl) (h : IRReaches fn callees ab post bid args P) :
    IRReaches fn callees ab (fun rv => post rv ∗ allocasUninit ab fn.allocas 0) bid args (P ∗ allocasUninit ab fn.allocas 0) := by
  rw [hno, show allocasUninit ab [] 0 = emp from rfl, sepConj_emp]
  exact IRReaches.mono_post (fun _ => Entails.of_eq (sepConj_emp _).symm) h
theorem fnAbiBridge_of_only {hints : FnHints} {entryBin : FnBlockInHint} {abiSpec : AbiSpec}
    {argCount retCount : Nat} {flavor : AbiFlavor}
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec) (hret : retCount ≤ 2 := by decide) :
    FnAbiBridge hints entryBin (abiCallSpec argCount retCount abiSpec) abiSpec flavor := by
  refine ⟨hstack, fun rb0 => ?_, fun rb0 rb' args retVals _ hargs hretM => ?_⟩
  · refine Entails.trans ?_ (sepExists_intro _ (readCallArgVals rb0 argCount))
    refine sepPure_intro (by rw [hlocs]; exact valsMatchEntryLocs_self argCount rb0) ?_
    change abiSpec.pre rb0 ⊢ abiCallPre abiSpec argCount (readCallArgVals rb0 argCount)
    rw [abiCallPre_read, honly.pre_eq]; exact Entails.rfl
  · rw [hlocs] at hargs; rw [hrets] at hretM; rw [valsMatchEntryLocs_eq hargs, valsMatchRetRegs_eq hret hretM]
    change abiCallPost abiSpec (readCallArgVals rb0 argCount) retCount (readCallRetVals rb' retCount) ⊢ abiSpec.post rb0 rb'
    rw [abiCallPost_read hret, honly.post_eq]; exact Entails.rfl
theorem fnAbiBridge_of_only_addr {hints : FnHints} {entryBin : FnBlockInHint} {abiSpec : AbiSpec}
    {argCount retCount : Nat} {flavor : AbiFlavor}
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec) (hret : retCount ≤ 2 := by decide) :
    FnAbiBridge hints entryBin (abiCallSpecAddr argCount retCount abiSpec) abiSpec flavor := by
  refine ⟨hstack, fun rb0 => ?_, fun rb0 rb' args retVals _ hargs hretM => ?_⟩
  · refine Entails.trans ?_ (sepExists_intro _ (readCallArgVals rb0 argCount))
    refine sepPure_intro (by rw [hlocs]; exact valsMatchEntryLocs_self argCount rb0) ?_
    change abiSpec.pre rb0 ⊢ abiCallPre abiSpec argCount (readCallArgVals rb0 argCount)
    rw [abiCallPre_read, honly.pre_eq]; exact Entails.rfl
  · rw [hlocs] at hargs; rw [hrets] at hretM; rw [valsMatchEntryLocs_eq hargs, valsMatchRetRegs_eq hret hretM]
    change abiCallPostAddr abiSpec argCount retCount (readCallArgVals rb0 argCount) (readCallRetVals rb' retCount) ⊢ abiSpec.post rb0 rb'
    have hbeq : ((readCallArgVals rb0 argCount).length == argCount) = true := by
      rw [show (readCallArgVals rb0 argCount).length = argCount by simp [readCallArgVals]]
      exact beq_self_eq_true argCount
    unfold abiCallPostAddr
    rw [ite_eq_left hbeq]
    rw [← honly.post_eq rb0 rb']
    match retCount with | 0 | 1 | 2 => exact Entails.rfl | _ + 3 => omega
private theorem irFnOkAlloca_abiCallSpec_ctx
    {ctx : SepProp} {fn : IRFn} {callees : CalleeEnv} {argCount retCount : Nat} {abiSpec : AbiSpec}
    (hok : IRFnOkAllocaCtx ctx fn callees (abiCallSpec argCount retCount abiSpec)) :
    IRFnOkAlloca fn callees
      (abiCallSpec argCount retCount
        { stackNeed := abiSpec.stackNeed, pre := fun rb => ctx ∗ abiSpec.pre rb, post := abiSpec.post }) := by
  intro ab args hab
  have h := hok ab args hab
  cases hp : packArgsAux {} 0 argCount args with
  | none =>
    change IRReaches fn callees ab _ fn.entry args
      (Option.elim (packArgsAux {} 0 argCount args) ⌜False⌝ (fun rb => ctx ∗ abiSpec.pre rb) ∗ _) _
    rw [hp]; exact IRReaches.pure_left False.elim
  | some _ =>
    change IRReaches fn callees ab _ fn.entry args
      (Option.elim (packArgsAux {} 0 argCount args) ⌜False⌝ (fun rb => ctx ∗ abiSpec.pre rb) ∗ _) _
    change IRReaches fn callees ab _ fn.entry args
      ((ctx ∗ Option.elim (packArgsAux {} 0 argCount args) ⌜False⌝ abiSpec.pre) ∗ _) _ at h
    rw [hp] at h ⊢
    exact h
section SoundWrappers
variable {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
  (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
  (argCount retCount : Nat) {entryBin : FnBlockInHint} {flavor : AbiFlavor}
theorem liftFnAtom_abi_sound (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound atom m hints fn callees (abiCallSpec argCount retCount abiSpec) abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees (fnAbiBridge_of_only hlocs hrets hstack honly hret) hok hcallAddr
theorem liftFnAtom_abi_sound_withMaxCalleeStack (mcs : Nat) (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true) (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin) (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount) (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec) (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sound atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx (checkFnDecompiled_withMaxCalleeStack mcs hdec)
    (allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hlocs hrets hstack honly hcallees hok hret hcallAddr
theorem liftFnAtom_abi_sound_alloca (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAlloca fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound_alloca atom m hints fn callees (abiCallSpec argCount retCount abiSpec) abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees (fnAbiBridge_of_only hlocs hrets hstack honly hret) hok halign hnonnull hcallAddr
theorem liftFnAtom_abi_sound_alloca_bounds (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaBounds fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound_alloca_bounds atom m hints fn callees (abiCallSpec argCount retCount abiSpec) abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees (fnAbiBridge_of_only hlocs hrets hstack honly hret) hok hnonnull hcallAddr
theorem liftFnAtom_abi_sound_withMaxCalleeStack_alloca (mcs : Nat) (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true) (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin) (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount) (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec) (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAlloca fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sound_alloca atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx (checkFnDecompiled_withMaxCalleeStack mcs hdec)
    (allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hlocs hrets hstack honly hcallees hok hret halign hnonnull hcallAddr
/-- Alias for `liftFnAtom_abi_sound_withMaxCalleeStack_alloca`. -/
theorem liftFnAtom_abi_sound_alloca_withMaxCalleeStack (mcs : Nat) (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true) (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin) (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount) (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec) (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAlloca fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sound_withMaxCalleeStack_alloca atom m hints fn callees abiSpec argCount retCount mcs
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hok hret halign hnonnull hcallAddr
/-- Persistent-context variant of `liftFnAtom_abi_sound_alloca` duplicating `ctx` into the
    `LowIR` precondition via `abiCallOk_conseq_ctx`. -/
theorem liftFnAtom_abi_sound_alloca_ctx (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaCtx ctx fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  abiCallOk_conseq_ctx
    (spec := { stackNeed := abiSpec.stackNeed, pre := fun rb => ctx ∗ abiSpec.pre rb, post := abiSpec.post })
    (Nat.le_refl _) (fun _ => Entails.rfl) (fun _ _ => Entails.rfl)
    (liftFnAtom_abi_sound_alloca atom m hints fn callees
      { stackNeed := abiSpec.stackNeed, pre := fun rb => ctx ∗ abiSpec.pre rb, post := abiSpec.post }
      argCount retCount hctx hdec hall64 hentryBin hlocs hrets hstack
      ⟨fun rb => congrArg (ctx ∗ ·) (honly.pre_eq rb), honly.post_eq⟩
      hcallees (irFnOkAlloca_abiCallSpec_ctx hok) hret halign hnonnull hcallAddr)
/-- Persistent-context `maxCalleeStack`-overriding variant of `liftFnAtom_abi_sound_alloca_ctx`. -/
theorem liftFnAtom_abi_sound_alloca_withMaxCalleeStack_ctx (mcs : Nat) (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true) (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin) (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount) (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec) (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaCtx ctx fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sound_alloca_ctx atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx (checkFnDecompiled_withMaxCalleeStack mcs hdec)
    (allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hlocs hrets hstack honly hcallees hok hret halign hnonnull hcallAddr
/-- Alias for `liftFnAtom_abi_sound_alloca_withMaxCalleeStack_ctx`. -/
theorem liftFnAtom_abi_sound_withMaxCalleeStack_alloca_ctx (mcs : Nat) (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true) (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin) (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount) (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec) (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaCtx ctx fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sound_alloca_withMaxCalleeStack_ctx atom m hints fn callees abiSpec argCount retCount mcs
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hok hret halign hnonnull hcallAddr
theorem liftFnAtom_abi_sound_withMaxCalleeStack_alloca_bounds (mcs : Nat) (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true) (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin) (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec) (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaBounds fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sound_alloca_bounds atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx (checkFnDecompiled_withMaxCalleeStack mcs hdec)
    (allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hlocs hrets hstack honly hcallees hok hret hnonnull hcallAddr

/-- Tail-call-aware variant of `liftFnAtom_abi_sound` accepting `CalleeAbiEnvTail` so `.jump26`
    tail callees only need `callee.stackNeed ≤ hints.layout.frameSize + hints.layout.maxCalleeStack`. -/
theorem liftFnAtom_abi_sound_tail (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx hints.layout.maxCalleeStack
      (hints.layout.frameSize + hints.layout.maxCalleeStack) m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound_tail atom m hints fn callees (abiCallSpec argCount retCount abiSpec) abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees (fnAbiBridge_of_only hlocs hrets hstack honly hret) hok hcallAddr

/-- Tail-call-aware variant of `liftFnAtom_abi_sound_withMaxCalleeStack`. -/
theorem liftFnAtom_abi_sound_withMaxCalleeStack_tail (mcs : Nat) (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true) (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin) (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount) (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx mcs (hints.layout.frameSize + mcs) m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sound_tail atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx (checkFnDecompiled_withMaxCalleeStack mcs hdec)
    (allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hlocs hrets hstack honly hcallees hok hret hcallAddr
/-- Multi-entry variant of `liftFnAtom_abi_sound` concluding `AbiCallOk` at `pl.atomAddr atom.id + m.entryOff`. -/
theorem liftFnAtom_abi_sound_at (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiledAt atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id + BitVec.ofNat 64 m.entryOff) ctx abiSpec flavor :=
  liftFnAtom_sound_at atom m hints fn callees (abiCallSpec argCount retCount abiSpec) abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees (fnAbiBridge_of_only hlocs hrets hstack honly hret) hok hcallAddr

/-- Tail-call-aware multi-entry variant of `liftFnAtom_abi_sound`. -/
theorem liftFnAtom_abi_sound_tail_at (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiledAt atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx hints.layout.maxCalleeStack
      (hints.layout.frameSize + hints.layout.maxCalleeStack) m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpec argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id + BitVec.ofNat 64 m.entryOff) ctx abiSpec flavor :=
  liftFnAtom_sound_tail_at atom m hints fn callees (abiCallSpec argCount retCount abiSpec) abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees (fnAbiBridge_of_only hlocs hrets hstack honly hret) hok hcallAddr

end SoundWrappers
theorem sepPure_frame_intro {P Q R : SepProp} {φ : Prop} (hφ : φ) (h : P ⊢ Q ∗ R) : P ⊢ (⌜φ⌝ ∗ Q) ∗ R :=
  Entails.trans h (sepConj_mono_left R (sepPure_intro hφ Entails.rfl))
theorem packArgsAux_0 (rb : MachineRegs) : packArgsAux rb 0 0 [] = some rb := rfl
theorem packArgsAux_1 (rb : MachineRegs) (a0) : packArgsAux rb 0 1 [.i64 a0] = some { rb with x0 := a0 } := rfl
theorem packArgsAux_2 (rb : MachineRegs) (a0 a1) : packArgsAux rb 0 2 [.i64 a0, .i64 a1] = some { rb with x0 := a0, x1 := a1 } := rfl
theorem packArgsAux_3 (rb : MachineRegs) (a0 a1 a2) : packArgsAux rb 0 3 [.i64 a0, .i64 a1, .i64 a2] = some { rb with x0 := a0, x1 := a1, x2 := a2 } := rfl
theorem packArgsAux_4 (rb : MachineRegs) (a0 a1 a2 a3) : packArgsAux rb 0 4 [.i64 a0, .i64 a1, .i64 a2, .i64 a3] = some { rb with x0 := a0, x1 := a1, x2 := a2, x3 := a3 } := rfl
theorem packArgsAux_5 (rb : MachineRegs) (a0 a1 a2 a3 a4) : packArgsAux rb 0 5 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] = some { rb with x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } := rfl
theorem packArgsAux_6 (rb : MachineRegs) (a0 a1 a2 a3 a4 a5) : packArgsAux rb 0 6 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] = some { rb with x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } := rfl
theorem packArgsAux_7 (rb : MachineRegs) (a0 a1 a2 a3 a4 a5 a6) : packArgsAux rb 0 7 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] = some { rb with x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } := rfl
theorem packArgsAux_8 (rb : MachineRegs) (a0 a1 a2 a3 a4 a5 a6 a7) : packArgsAux rb 0 8 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] = some { rb with x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } := rfl
@[simp] theorem readCallArgVals_0 (rb : MachineRegs) : readCallArgVals rb 0 = [] := rfl
@[simp] theorem readCallArgVals_1 (rb : MachineRegs) : readCallArgVals rb 1 = [.i64 rb.x0] := rfl
@[simp] theorem readCallArgVals_2 (rb : MachineRegs) : readCallArgVals rb 2 = [.i64 rb.x0, .i64 rb.x1] := rfl
@[simp] theorem readCallArgVals_3 (rb : MachineRegs) : readCallArgVals rb 3 = [.i64 rb.x0, .i64 rb.x1, .i64 rb.x2] := rfl
@[simp] theorem readCallArgVals_4 (rb : MachineRegs) : readCallArgVals rb 4 = [.i64 rb.x0, .i64 rb.x1, .i64 rb.x2, .i64 rb.x3] := rfl
@[simp] theorem readCallArgVals_5 (rb : MachineRegs) : readCallArgVals rb 5 = [.i64 rb.x0, .i64 rb.x1, .i64 rb.x2, .i64 rb.x3, .i64 rb.x4] := rfl
@[simp] theorem readCallArgVals_6 (rb : MachineRegs) : readCallArgVals rb 6 = [.i64 rb.x0, .i64 rb.x1, .i64 rb.x2, .i64 rb.x3, .i64 rb.x4, .i64 rb.x5] := rfl
@[simp] theorem readCallArgVals_7 (rb : MachineRegs) : readCallArgVals rb 7 = [.i64 rb.x0, .i64 rb.x1, .i64 rb.x2, .i64 rb.x3, .i64 rb.x4, .i64 rb.x5, .i64 rb.x6] := rfl
@[simp] theorem readCallArgVals_8 (rb : MachineRegs) : readCallArgVals rb 8 = [.i64 rb.x0, .i64 rb.x1, .i64 rb.x2, .i64 rb.x3, .i64 rb.x4, .i64 rb.x5, .i64 rb.x6, .i64 rb.x7] := rfl
theorem regsOfArgs_0 : regsOfArgs [] = {} := rfl
theorem regsOfArgs_1 (a0) : regsOfArgs [.i64 a0] = { x0 := a0 } := rfl
theorem regsOfArgs_2 (a0 a1) : regsOfArgs [.i64 a0, .i64 a1] = { x0 := a0, x1 := a1 } := rfl
theorem regsOfArgs_3 (a0 a1 a2) : regsOfArgs [.i64 a0, .i64 a1, .i64 a2] = { x0 := a0, x1 := a1, x2 := a2 } := rfl
theorem regsOfArgs_4 (a0 a1 a2 a3) : regsOfArgs [.i64 a0, .i64 a1, .i64 a2, .i64 a3] = { x0 := a0, x1 := a1, x2 := a2, x3 := a3 } := rfl
theorem regsOfArgs_5 (a0 a1 a2 a3 a4) : regsOfArgs [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] = { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } := rfl
theorem regsOfArgs_6 (a0 a1 a2 a3 a4 a5) : regsOfArgs [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] = { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } := rfl
theorem regsOfArgs_7 (a0 a1 a2 a3 a4 a5 a6) : regsOfArgs [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] = { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } := rfl
theorem regsOfArgs_8 (a0 a1 a2 a3 a4 a5 a6 a7) : regsOfArgs [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] = { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } := rfl
@[simp] theorem abiCallPre_0 (s) : abiCallPre s 0 [] = s.pre {} := rfl
@[simp] theorem abiCallPre_1 (s a0) : abiCallPre s 1 [.i64 a0] = s.pre { x0 := a0 } := rfl
@[simp] theorem abiCallPre_2 (s a0 a1) : abiCallPre s 2 [.i64 a0, .i64 a1] = s.pre { x0 := a0, x1 := a1 } := rfl
@[simp] theorem abiCallPre_3 (s a0 a1 a2) : abiCallPre s 3 [.i64 a0, .i64 a1, .i64 a2] = s.pre { x0 := a0, x1 := a1, x2 := a2 } := rfl
@[simp] theorem abiCallPre_4 (s a0 a1 a2 a3) : abiCallPre s 4 [.i64 a0, .i64 a1, .i64 a2, .i64 a3] = s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3 } := rfl
@[simp] theorem abiCallPre_5 (s a0 a1 a2 a3 a4) : abiCallPre s 5 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] = s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } := rfl
@[simp] theorem abiCallPre_6 (s a0 a1 a2 a3 a4 a5) : abiCallPre s 6 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] = s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } := rfl
@[simp] theorem abiCallPre_7 (s a0 a1 a2 a3 a4 a5 a6) : abiCallPre s 7 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] = s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } := rfl
@[simp] theorem abiCallPre_8 (s a0 a1 a2 a3 a4 a5 a6 a7) : abiCallPre s 8 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] = s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } := rfl
@[simp] theorem abiCallPost_0 (s : AbiSpec) (args : List Val) :
    abiCallPost s args 0 [] = s.post (regsOfArgs args) {} := rfl
theorem abiCallPost_0_nil (s : AbiSpec) (args : List Val) :
    abiCallPost s args 0 [] = s.post (regsOfArgs args) {} := rfl
@[simp] theorem abiCallPost_1 (s : AbiSpec) (args : List Val) (r0 : BitVec 64) :
    abiCallPost s args 1 [.i64 r0] = s.post (regsOfArgs args) { x0 := r0 } := rfl
@[simp] theorem abiCallPost_2 (s : AbiSpec) (args : List Val) (r0 r1 : BitVec 64) :
    abiCallPost s args 2 [.i64 r0, .i64 r1] = s.post (regsOfArgs args) { x0 := r0, x1 := r1 } := rfl
@[simp] theorem abiCallPostAddr_0_0 (s) : abiCallPostAddr s 0 0 [] [] = s.post {} {} := rfl
@[simp] theorem abiCallPostAddr_0_1 (s r0) : abiCallPostAddr s 0 1 [] [.i64 r0] = s.post {} { x0 := r0 } := rfl
@[simp] theorem abiCallPostAddr_0_2 (s r0 r1) : abiCallPostAddr s 0 2 [] [.i64 r0, .i64 r1] = s.post {} { x0 := r0, x1 := r1 } := rfl
@[simp] theorem abiCallPostAddr_1_0 (s a0) : abiCallPostAddr s 1 0 [.i64 a0] [] = s.post { x0 := a0 } {} := rfl
@[simp] theorem abiCallPostAddr_1_1 (s a0 r0) : abiCallPostAddr s 1 1 [.i64 a0] [.i64 r0] = s.post { x0 := a0 } { x0 := r0 } := rfl
@[simp] theorem abiCallPostAddr_1_2 (s a0 r0 r1) : abiCallPostAddr s 1 2 [.i64 a0] [.i64 r0, .i64 r1] = s.post { x0 := a0 } { x0 := r0, x1 := r1 } := rfl
@[simp] theorem abiCallPostAddr_2_0 (s a0 a1) : abiCallPostAddr s 2 0 [.i64 a0, .i64 a1] [] = s.post { x0 := a0, x1 := a1 } {} := rfl
@[simp] theorem abiCallPostAddr_2_1 (s a0 a1 r0) : abiCallPostAddr s 2 1 [.i64 a0, .i64 a1] [.i64 r0] = s.post { x0 := a0, x1 := a1 } { x0 := r0 } := rfl
@[simp] theorem abiCallPostAddr_2_2 (s a0 a1 r0 r1) : abiCallPostAddr s 2 2 [.i64 a0, .i64 a1] [.i64 r0, .i64 r1] = s.post { x0 := a0, x1 := a1 } { x0 := r0, x1 := r1 } := rfl
@[simp] theorem abiCallPostAddr_3_0 (s a0 a1 a2) : abiCallPostAddr s 3 0 [.i64 a0, .i64 a1, .i64 a2] [] = s.post { x0 := a0, x1 := a1, x2 := a2 } {} := rfl
@[simp] theorem abiCallPostAddr_3_1 (s a0 a1 a2 r0) : abiCallPostAddr s 3 1 [.i64 a0, .i64 a1, .i64 a2] [.i64 r0] = s.post { x0 := a0, x1 := a1, x2 := a2 } { x0 := r0 } := rfl
@[simp] theorem abiCallPostAddr_3_2 (s a0 a1 a2 r0 r1) : abiCallPostAddr s 3 2 [.i64 a0, .i64 a1, .i64 a2] [.i64 r0, .i64 r1] = s.post { x0 := a0, x1 := a1, x2 := a2 } { x0 := r0, x1 := r1 } := rfl
@[simp] theorem abiCallPostAddr_4_0 (s a0 a1 a2 a3) : abiCallPostAddr s 4 0 [.i64 a0, .i64 a1, .i64 a2, .i64 a3] [] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3 } {} := rfl
@[simp] theorem abiCallPostAddr_4_1 (s a0 a1 a2 a3 r0) : abiCallPostAddr s 4 1 [.i64 a0, .i64 a1, .i64 a2, .i64 a3] [.i64 r0] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3 } { x0 := r0 } := rfl
@[simp] theorem abiCallPostAddr_4_2 (s a0 a1 a2 a3 r0 r1) : abiCallPostAddr s 4 2 [.i64 a0, .i64 a1, .i64 a2, .i64 a3] [.i64 r0, .i64 r1] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3 } { x0 := r0, x1 := r1 } := rfl
@[simp] theorem abiCallPostAddr_5_0 (s a0 a1 a2 a3 a4) : abiCallPostAddr s 5 0 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] [] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } {} := rfl
@[simp] theorem abiCallPostAddr_5_1 (s a0 a1 a2 a3 a4 r0) : abiCallPostAddr s 5 1 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] [.i64 r0] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } { x0 := r0 } := rfl
@[simp] theorem abiCallPostAddr_5_2 (s a0 a1 a2 a3 a4 r0 r1) : abiCallPostAddr s 5 2 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] [.i64 r0, .i64 r1] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } { x0 := r0, x1 := r1 } := rfl
@[simp] theorem abiCallPostAddr_6_0 (s a0 a1 a2 a3 a4 a5) : abiCallPostAddr s 6 0 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] [] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } {} := rfl
@[simp] theorem abiCallPostAddr_6_1 (s a0 a1 a2 a3 a4 a5 r0) : abiCallPostAddr s 6 1 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] [.i64 r0] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } { x0 := r0 } := rfl
@[simp] theorem abiCallPostAddr_6_2 (s a0 a1 a2 a3 a4 a5 r0 r1) : abiCallPostAddr s 6 2 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] [.i64 r0, .i64 r1] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } { x0 := r0, x1 := r1 } := rfl
@[simp] theorem abiCallPostAddr_7_0 (s a0 a1 a2 a3 a4 a5 a6) : abiCallPostAddr s 7 0 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] [] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } {} := rfl
@[simp] theorem abiCallPostAddr_7_1 (s a0 a1 a2 a3 a4 a5 a6 r0) : abiCallPostAddr s 7 1 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] [.i64 r0] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } { x0 := r0 } := rfl
@[simp] theorem abiCallPostAddr_7_2 (s a0 a1 a2 a3 a4 a5 a6 r0 r1) : abiCallPostAddr s 7 2 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] [.i64 r0, .i64 r1] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } { x0 := r0, x1 := r1 } := rfl
@[simp] theorem abiCallPostAddr_8_0 (s a0 a1 a2 a3 a4 a5 a6 a7) : abiCallPostAddr s 8 0 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] [] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } {} := rfl
@[simp] theorem abiCallPostAddr_8_1 (s a0 a1 a2 a3 a4 a5 a6 a7 r0) : abiCallPostAddr s 8 1 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] [.i64 r0] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } { x0 := r0 } := rfl
@[simp] theorem abiCallPostAddr_8_2 (s a0 a1 a2 a3 a4 a5 a6 a7 r0 r1) : abiCallPostAddr s 8 2 [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] [.i64 r0, .i64 r1] = s.post { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } { x0 := r0, x1 := r1 } := rfl

/-! ## 5. Indirect Result (`x8` `sret`) ABI Bridge (`[x8, x0..x{n-1}]`) -/

@[expose] def abiEntryLocsSret (n : Nat) : List (Loc × Ty) := (.gpr 8#5, .i64) :: abiEntryLocs n
@[expose] def readCallArgValsSret (rb : MachineRegs) (n : Nat) : List Val := .i64 rb.x8 :: readCallArgVals rb n
@[expose] def packArgsSret (n : Nat) : List Val → Option MachineRegs
  | .i64 sret :: rest => packArgsAux { x8 := sret } 0 n rest | _ => none
@[expose] def regsOfArgsSret : List Val → MachineRegs
  | [.i64 sret] => { x8 := sret }
  | [.i64 sret, .i64 a0] => { x8 := sret, x0 := a0 }
  | [.i64 sret, .i64 a0, .i64 a1] => { x8 := sret, x0 := a0, x1 := a1 }
  | [.i64 sret, .i64 a0, .i64 a1, .i64 a2] => { x8 := sret, x0 := a0, x1 := a1, x2 := a2 }
  | [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] =>
      { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3 }
  | [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] =>
      { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 }
  | [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] =>
      { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 }
  | [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] =>
      { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 }
  | [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] =>
      { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 }
  | .i64 sret :: rest => (packArgsAux { x8 := sret } 0 rest.length rest).getD {}
  | _ => {}
theorem regsOfArgsSret_eq_packArgsAux (sret : BitVec 64) (rest : List Val) :
    regsOfArgsSret (.i64 sret :: rest) = (packArgsAux { x8 := sret } 0 rest.length rest).getD {} := by
  unfold regsOfArgsSret
  split
  all_goals first | (rename_i h; cases h; rfl) | (rename_i h; exact False.elim (h sret rest rfl))
@[expose] def abiCallPreSret (s : AbiSpec) (argCount : Nat) (args : List Val) : SepProp :=
  Option.elim (packArgsSret argCount args) ⌜False⌝ s.pre
@[expose] def abiCallPostSret (s : AbiSpec) (args : List Val) : Nat → List Val → SepProp
  | 0, [] => s.post (regsOfArgsSret args) {} | 1, [.i64 r0] => s.post (regsOfArgsSret args) { x0 := r0 }
  | 2, [.i64 r0, .i64 r1] => s.post (regsOfArgsSret args) { x0 := r0, x1 := r1 } | _, _ => ⌜False⌝
/-- Lift a `Carbon.AbiSpec` with `x8` indirect result pointer (`[x8, x0..x{argCount-1}]`, `0..2` `i64` rets). -/
@[expose] def abiCallSpecSret (argCount retCount : Nat) (s : AbiSpec) : IRCallSpec :=
  { pre := abiCallPreSret s argCount, post := fun args rv => abiCallPostSret s args retCount rv }
theorem packArgsSret_0 (sret) : packArgsSret 0 [.i64 sret] = some { x8 := sret } := rfl
theorem packArgsSret_1 (sret a0) : packArgsSret 1 [.i64 sret, .i64 a0] = some { x8 := sret, x0 := a0 } := rfl
theorem packArgsSret_2 (sret a0 a1) : packArgsSret 2 [.i64 sret, .i64 a0, .i64 a1] = some { x8 := sret, x0 := a0, x1 := a1 } := rfl
theorem packArgsSret_3 (sret a0 a1 a2) : packArgsSret 3 [.i64 sret, .i64 a0, .i64 a1, .i64 a2] = some { x8 := sret, x0 := a0, x1 := a1, x2 := a2 } := rfl
theorem packArgsSret_4 (sret a0 a1 a2 a3) : packArgsSret 4 [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] = some { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3 } := rfl
theorem packArgsSret_5 (sret a0 a1 a2 a3 a4) : packArgsSret 5 [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] = some { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } := rfl
theorem packArgsSret_6 (sret a0 a1 a2 a3 a4 a5) : packArgsSret 6 [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] = some { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } := rfl
theorem packArgsSret_7 (sret a0 a1 a2 a3 a4 a5 a6) : packArgsSret 7 [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] = some { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } := rfl
theorem packArgsSret_8 (sret a0 a1 a2 a3 a4 a5 a6 a7) : packArgsSret 8 [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] = some { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } := rfl
theorem readCallArgValsSret_0 (rb : MachineRegs) : readCallArgValsSret rb 0 = [.i64 rb.x8] := rfl
theorem readCallArgValsSret_1 (rb : MachineRegs) : readCallArgValsSret rb 1 = [.i64 rb.x8, .i64 rb.x0] := rfl
theorem readCallArgValsSret_2 (rb : MachineRegs) : readCallArgValsSret rb 2 = [.i64 rb.x8, .i64 rb.x0, .i64 rb.x1] := rfl
theorem readCallArgValsSret_3 (rb : MachineRegs) : readCallArgValsSret rb 3 = [.i64 rb.x8, .i64 rb.x0, .i64 rb.x1, .i64 rb.x2] := rfl
theorem readCallArgValsSret_4 (rb : MachineRegs) : readCallArgValsSret rb 4 = [.i64 rb.x8, .i64 rb.x0, .i64 rb.x1, .i64 rb.x2, .i64 rb.x3] := rfl
theorem readCallArgValsSret_5 (rb : MachineRegs) : readCallArgValsSret rb 5 = [.i64 rb.x8, .i64 rb.x0, .i64 rb.x1, .i64 rb.x2, .i64 rb.x3, .i64 rb.x4] := rfl
theorem readCallArgValsSret_6 (rb : MachineRegs) : readCallArgValsSret rb 6 = [.i64 rb.x8, .i64 rb.x0, .i64 rb.x1, .i64 rb.x2, .i64 rb.x3, .i64 rb.x4, .i64 rb.x5] := rfl
theorem readCallArgValsSret_7 (rb : MachineRegs) : readCallArgValsSret rb 7 = [.i64 rb.x8, .i64 rb.x0, .i64 rb.x1, .i64 rb.x2, .i64 rb.x3, .i64 rb.x4, .i64 rb.x5, .i64 rb.x6] := rfl
theorem readCallArgValsSret_8 (rb : MachineRegs) : readCallArgValsSret rb 8 = [.i64 rb.x8, .i64 rb.x0, .i64 rb.x1, .i64 rb.x2, .i64 rb.x3, .i64 rb.x4, .i64 rb.x5, .i64 rb.x6, .i64 rb.x7] := rfl
theorem regsOfArgsSret_0 (sret) : regsOfArgsSret [.i64 sret] = { x8 := sret } := rfl
theorem regsOfArgsSret_1 (sret a0) : regsOfArgsSret [.i64 sret, .i64 a0] = { x8 := sret, x0 := a0 } := rfl
theorem regsOfArgsSret_2 (sret a0 a1) : regsOfArgsSret [.i64 sret, .i64 a0, .i64 a1] = { x8 := sret, x0 := a0, x1 := a1 } := rfl
theorem regsOfArgsSret_3 (sret a0 a1 a2) : regsOfArgsSret [.i64 sret, .i64 a0, .i64 a1, .i64 a2] = { x8 := sret, x0 := a0, x1 := a1, x2 := a2 } := rfl
theorem regsOfArgsSret_4 (sret a0 a1 a2 a3) : regsOfArgsSret [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] = { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3 } := rfl
theorem regsOfArgsSret_5 (sret a0 a1 a2 a3 a4) : regsOfArgsSret [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] = { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } := rfl
theorem regsOfArgsSret_6 (sret a0 a1 a2 a3 a4 a5) : regsOfArgsSret [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] = { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } := rfl
theorem regsOfArgsSret_7 (sret a0 a1 a2 a3 a4 a5 a6) : regsOfArgsSret [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] = { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } := rfl
theorem regsOfArgsSret_8 (sret a0 a1 a2 a3 a4 a5 a6 a7) : regsOfArgsSret [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] = { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } := rfl
theorem abiCallPreSret_0 (s sret) : abiCallPreSret s 0 [.i64 sret] = s.pre { x8 := sret } := rfl
theorem abiCallPreSret_1 (s sret a0) : abiCallPreSret s 1 [.i64 sret, .i64 a0] = s.pre { x8 := sret, x0 := a0 } := rfl
theorem abiCallPreSret_2 (s sret a0 a1) : abiCallPreSret s 2 [.i64 sret, .i64 a0, .i64 a1] = s.pre { x8 := sret, x0 := a0, x1 := a1 } := rfl
theorem abiCallPreSret_3 (s sret a0 a1 a2) : abiCallPreSret s 3 [.i64 sret, .i64 a0, .i64 a1, .i64 a2] = s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2 } := rfl
theorem abiCallPreSret_4 (s sret a0 a1 a2 a3) : abiCallPreSret s 4 [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] = s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3 } := rfl
theorem abiCallPreSret_5 (s sret a0 a1 a2 a3 a4) : abiCallPreSret s 5 [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] = s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } := rfl
theorem abiCallPreSret_6 (s sret a0 a1 a2 a3 a4 a5) : abiCallPreSret s 6 [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] = s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } := rfl
theorem abiCallPreSret_7 (s sret a0 a1 a2 a3 a4 a5 a6) : abiCallPreSret s 7 [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] = s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } := rfl
theorem abiCallPreSret_8 (s sret a0 a1 a2 a3 a4 a5 a6 a7) : abiCallPreSret s 8 [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] = s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } := rfl
@[simp] theorem abiCallPostSret_0 (s : AbiSpec) (args : List Val) :
    abiCallPostSret s args 0 [] = s.post (regsOfArgsSret args) {} := rfl
theorem abiCallPostSret_0_nil (s : AbiSpec) (args : List Val) :
    abiCallPostSret s args 0 [] = s.post (regsOfArgsSret args) {} := rfl
@[simp] theorem abiCallPostSret_1 (s : AbiSpec) (args : List Val) (r0 : BitVec 64) :
    abiCallPostSret s args 1 [.i64 r0] = s.post (regsOfArgsSret args) { x0 := r0 } := rfl
@[simp] theorem abiCallPostSret_2 (s : AbiSpec) (args : List Val) (r0 r1 : BitVec 64) :
    abiCallPostSret s args 2 [.i64 r0, .i64 r1] = s.post (regsOfArgsSret args) { x0 := r0, x1 := r1 } := rfl
macro "ir_abi_simp" : tactic => `(tactic| (
  try dsimp only [envGetList, envGet]
  simp only [abiCallSpec, abiCallSpecAddr, abiCallSpecSret,
    abiCallPost_0, abiCallPost_1, abiCallPost_2,
    abiCallPostSret_0, abiCallPostSret_1, abiCallPostSret_2,
    abiCallPost, abiCallPostSret,
    abiCallPre_0, abiCallPre_1, abiCallPre_2, abiCallPre_3, abiCallPre_4,
    abiCallPre_5, abiCallPre_6, abiCallPre_7, abiCallPre_8,
    abiCallPreSret_0, abiCallPreSret_1, abiCallPreSret_2, abiCallPreSret_3, abiCallPreSret_4,
    abiCallPreSret_5, abiCallPreSret_6, abiCallPreSret_7, abiCallPreSret_8,
    abiCallPostAddr_0_0, abiCallPostAddr_0_1, abiCallPostAddr_0_2,
    abiCallPostAddr_1_0, abiCallPostAddr_1_1, abiCallPostAddr_1_2,
    abiCallPostAddr_2_0, abiCallPostAddr_2_1, abiCallPostAddr_2_2,
    abiCallPostAddr_3_0, abiCallPostAddr_3_1, abiCallPostAddr_3_2,
    abiCallPostAddr_4_0, abiCallPostAddr_4_1, abiCallPostAddr_4_2,
    abiCallPostAddr_5_0, abiCallPostAddr_5_1, abiCallPostAddr_5_2,
    abiCallPostAddr_6_0, abiCallPostAddr_6_1, abiCallPostAddr_6_2,
    abiCallPostAddr_7_0, abiCallPostAddr_7_1, abiCallPostAddr_7_2,
    abiCallPostAddr_8_0, abiCallPostAddr_8_1, abiCallPostAddr_8_2,
    regsOfArgs_0, regsOfArgs_1, regsOfArgs_2, regsOfArgs_3, regsOfArgs_4,
    regsOfArgs_5, regsOfArgs_6, regsOfArgs_7, regsOfArgs_8,
    regsOfArgsSret_0, regsOfArgsSret_1, regsOfArgsSret_2, regsOfArgsSret_3, regsOfArgsSret_4,
    regsOfArgsSret_5, regsOfArgsSret_6, regsOfArgsSret_7, regsOfArgsSret_8]))
theorem valsMatchCallArgsSret_eq {rb : MachineRegs} {n : Nat} {args : List Val}
    (h : valsMatchCallArgsSret rb n args) : args = readCallArgValsSret rb n := by
  rcases h with ⟨rest, rfl, hrest⟩
  rw [valsMatchCallArgs_eq hrest]; rfl
theorem valsMatchEntryLocs_sret_self (n : Nat) (rb : MachineRegs) :
    valsMatchEntryLocs rb (abiEntryLocsSret n) (readCallArgValsSret rb n) :=
  ⟨rfl, valsMatchEntryLocs_self n rb⟩
theorem valsMatchEntryLocs_sret_eq {rb : MachineRegs} {n : Nat} {args : List Val}
    (h : valsMatchEntryLocs rb (abiEntryLocsSret n) args) : args = readCallArgValsSret rb n := by
  cases args with
  | nil => exact False.elim h
  | cons v rest =>
    cases v with
    | i64 _ => rcases h with ⟨hv, hrest⟩; rw [← hv, valsMatchEntryLocs_eq hrest]; rfl
    | i32 _ | v128 _ | flags _ => exact False.elim h
/-- Witness that `s` inspects only `x8`, `x0..x(argCount-1)`, and `x0..x(retCount-1)`; `{}` discharges standard specs. -/
structure OnlyArgsRetsSret (argCount retCount : Nat) (s : AbiSpec) : Prop where
  pre_eq : ∀ rb : MachineRegs, s.pre (regsOfArgsSret (readCallArgValsSret rb argCount)) = s.pre rb := by intro _; rfl
  post_eq : ∀ rb rb' : MachineRegs,
    s.post (regsOfArgsSret (readCallArgValsSret rb argCount)) (regsOfRets (readCallRetVals rb' retCount)) =
      s.post rb rb' := by intro _ _; rfl
private theorem onlyArgsRetsSret_frame {n r : Nat} {s : AbiSpec} (h : OnlyArgsRetsSret n r s)
    (upd : MachineRegs → BitVec 64 → MachineRegs)
    (hargs : ∀ rb v, readCallArgValsSret (upd rb v) n = readCallArgValsSret rb n) :
    (∀ rb v, s.pre (upd rb v) = s.pre rb) ∧ (∀ rb rb' v, s.post (upd rb v) rb' = s.post rb rb') :=
  ⟨fun rb v => by rw [← h.pre_eq (upd rb v), hargs, h.pre_eq],
   fun rb rb' v => by rw [← h.post_eq (upd rb v) rb', hargs, h.post_eq]⟩
theorem OnlyArgsRetsSret.frameX30 {n r : Nat} {s : AbiSpec} (hn : n ≤ 8) (h : OnlyArgsRetsSret n r s) : s.FrameX30 :=
  onlyArgsRetsSret_frame h (fun rb v => { rb with x30 := v }) fun _ _ => by
    match n with | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 => rfl | _ + 9 => omega
theorem OnlyArgsRetsSret.frameX16 {n r : Nat} {s : AbiSpec} (hn : n ≤ 8) (h : OnlyArgsRetsSret n r s) : s.FrameX16 :=
  onlyArgsRetsSret_frame h (fun rb v => { rb with x16 := v }) fun _ _ => by
    match n with | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 => rfl | _ + 9 => omega
private theorem abiCallPreSret_read (n : Nat) (s : AbiSpec) (rb : MachineRegs) :
    abiCallPreSret s n (readCallArgValsSret rb n) = s.pre (regsOfArgsSret (readCallArgValsSret rb n)) := by
  obtain ⟨out, hout⟩ := packArgsAux_read (n := n) rb 0 { x8 := rb.x8 }
  have hlen : (readCallArgVals rb n).length = n := by simp [readCallArgVals]
  have hout' : packArgsAux { x8 := rb.x8 } 0 n (readCallArgVals rb n) = some out := by
    simpa [readCallArgVals] using hout
  simp only [abiCallPreSret, readCallArgValsSret, packArgsSret]
  rw [regsOfArgsSret_eq_packArgsAux, hlen, hout']; rfl
private theorem abiCallPostSret_read {r : Nat} (hr : r ≤ 2) (s : AbiSpec) (args : List Val) (rb' : MachineRegs) :
    abiCallPostSret s args r (readCallRetVals rb' r) = s.post (regsOfArgsSret args) (regsOfRets (readCallRetVals rb' r)) := by
  match r with | 0 | 1 | 2 => rfl | _ + 3 => omega
theorem abiCallPreSret_entails_of_only {n r : Nat} {s : AbiSpec} (honly : OnlyArgsRetsSret n r s)
    {rb : MachineRegs} {args : List Val} (hargs : valsMatchCallArgsSret rb n args) :
    (abiCallSpecSret n r s).pre args ⊢ s.pre rb := by
  rw [valsMatchCallArgsSret_eq hargs]; change abiCallPreSret s n (readCallArgValsSret rb n) ⊢ s.pre rb
  rw [abiCallPreSret_read, honly.pre_eq]; exact Entails.rfl
theorem abiCallPostSret_entails_of_only {n r : Nat} {s : AbiSpec} (hr : r ≤ 2) (honly : OnlyArgsRetsSret n r s)
    {rb rb' : MachineRegs} {args : List Val} (hargs : valsMatchCallArgsSret rb n args) :
    s.post rb rb' ⊢ (abiCallSpecSret n r s).post args (readCallRetVals rb' r) := by
  rw [valsMatchCallArgsSret_eq hargs]
  change s.post rb rb' ⊢ abiCallPostSret s (readCallArgValsSret rb n) r (readCallRetVals rb' r)
  rw [abiCallPostSret_read hr, honly.post_eq]; exact Entails.rfl

section SretCalleeBuilders
variable {onExit : ProcessOutcome → Prop} {atom : CodeAtom} {pl : LinkPlacement}
  {ctx : SepProp} {maxCalleeStack : Nat} {symSigs : List (TargetRef × Nat × Nat)}
  {sretSyms : List SymId} {flavor : AbiFlavor}
theorem calleeEntryOk_abi_sret_atTargetAddend {symId : SymId} {sigTarget : TargetRef} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} (hsig : symSigs[symId]? = some (sigTarget, argCount, retCount))
    (hok : ∀ off target addend irSpec,
      effectiveCallTarget target addend = sigTarget →
      validCallAddend target addend = true →
      (∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = addend ∧ r.target = target) →
      P irSpec → ∃ abiSpec : AbiSpec,
        irSpec = abiCallSpecSret argCount retCount abiSpec ∧ OnlyArgsRetsSret argCount retCount abiSpec ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.callTargetAddend atom.id off target addend) ctx abiSpec flavor)
    (hself : ∀ off irSpec, sigTarget = .atom atom.id 0 → relocSiteAt atom.relocs off = none →
      P irSpec → ∃ abiSpec : AbiSpec,
        irSpec = abiCallSpecSret argCount retCount abiSpec ∧ OnlyArgsRetsSret argCount retCount abiSpec ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hndef : pl.isUndefWeakTarget sigTarget = false := by first | rfl | decide)
    (hsret : sretSyms.contains symId = true := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor := by
  have hmk : ∀ (addr : BitVec 64) (irSpec : IRCallSpec) (abiSpec : AbiSpec),
      irSpec = abiCallSpecSret argCount retCount abiSpec →
      OnlyArgsRetsSret argCount retCount abiSpec →
      abiSpec.stackNeed ≤ maxCalleeStack →
      AbiCallOk onExit addr ctx abiSpec flavor →
      ∃ abiSpec : AbiSpec, abiSpec.FrameX30 ∧ abiSpec.stackNeed ≤ maxCalleeStack ∧
        AbiCallOk onExit addr ctx abiSpec flavor ∧
        (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
        (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals → CalleeSavedPreservedFor flavor rb rb' →
          abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount)) := by
    intro addr irSpec abiSpec heq honly hstack habi
    subst heq
    exact ⟨abiSpec, honly.frameX30 harg, hstack, habi,
      fun _ _ h => abiCallPreSret_entails_of_only honly (by rw [valsMatchCallArgsBy, hsret] at h; exact h),
      fun _ _ _ h _ => abiCallPostSret_entails_of_only hret honly (by rw [valsMatchCallArgsBy, hsret] at h; exact h)⟩
  intro off tgt ac rc irSpec hP hsig' hrel _ _
  rw [hsig] at hsig'; simp only [Option.some.injEq, Prod.mk.injEq] at hsig'; rcases hsig' with ⟨rfl, rfl, rfl⟩
  cases sigTarget with
  | sym name weak =>
    obtain ⟨abiSpec, heq, honly, hstack, habi⟩ :=
      hok off (.sym name weak) 0 irSpec rfl rfl hrel hP
    exact ⟨hndef, hmk _ irSpec abiSpec heq honly hstack
      (by simpa [LinkPlacement.callTargetAddend, LinkPlacement.callTarget] using habi)⟩
  | atom id secOff =>
    cases secOff with
    | zero =>
      dsimp only at hrel ⊢
      by_cases hid : (id == atom.id) = true
      · rw [hid] at hrel ⊢; simp only [↓reduceIte] at hrel ⊢
        rcases hrel with hrel | hnone
        · rcases hrel with ⟨r, hr, hk, ha, ht⟩
          rw [hr]
          obtain ⟨abiSpec, heq, honly, hstack, habi⟩ :=
            hok off (.atom id 0) 0 irSpec (by simp [effectiveCallTarget]) rfl ⟨r, hr, hk, ha, ht⟩ hP
          exact ⟨hndef, hmk _ irSpec abiSpec heq honly hstack
            (by simpa [LinkPlacement.callTargetAddend, LinkPlacement.callTarget] using habi)⟩
        · rw [hnone]
          have hid' : id = atom.id := beq_iff_eq.mp hid
          obtain ⟨abiSpec, heq, honly, hstack, habi⟩ :=
            hself off irSpec (by rw [hid']) hnone hP
          exact ⟨hndef, hmk _ irSpec abiSpec heq honly hstack habi⟩
      · rw [Bool.eq_false_iff.mpr hid] at hrel ⊢; simp only [Bool.false_eq_true, ↓reduceIte] at hrel ⊢
        obtain ⟨abiSpec, heq, honly, hstack, habi⟩ :=
          hok off (.atom id 0) 0 irSpec (by simp [effectiveCallTarget]) rfl hrel hP
        exact ⟨hndef, hmk _ irSpec abiSpec heq honly hstack
          (by simpa [LinkPlacement.callTargetAddend, LinkPlacement.callTarget] using habi)⟩
    | succ k =>
      dsimp only at hrel ⊢
      rcases hrel with ⟨r, hr, hk, hva, heff⟩
      rw [hr]
      obtain ⟨abiSpec, heq, honly, hstack, habi⟩ :=
        hok off r.target r.addend irSpec heff hva ⟨r, hr, hk, rfl, rfl⟩ hP
      exact ⟨hndef, hmk _ irSpec abiSpec heq honly hstack habi⟩
theorem calleeEntryOk_abi_sret_atTarget {symId : SymId} {target : TargetRef} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} (hsig : symSigs[symId]? = some (target, argCount, retCount))
    (hok : ∀ off irSpec,
      (∃ r, relocSiteAt atom.relocs off = some r ∧ (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = 0 ∧ r.target = target) →
      P irSpec → ∃ abiSpec : AbiSpec,
        irSpec = abiCallSpecSret argCount retCount abiSpec ∧ OnlyArgsRetsSret argCount retCount abiSpec ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.callTarget atom.id off target) ctx abiSpec flavor)
    (hself : ∀ off irSpec, target = .atom atom.id 0 → relocSiteAt atom.relocs off = none →
      P irSpec → ∃ abiSpec : AbiSpec,
        irSpec = abiCallSpecSret argCount retCount abiSpec ∧ OnlyArgsRetsSret argCount retCount abiSpec ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hndef : pl.isUndefWeakTarget target = false := by first | rfl | decide)
    (hsret : sretSyms.contains symId = true := by decide)
    (hz : isZeroOffTarget target = true := by rfl) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_sret_atTargetAddend hsig
    (fun off tgt addend irSpec heff hva hreloc hP => by
      obtain ⟨rfl, rfl⟩ := effectiveCallTarget_eq_of_zero heff hva hz
      obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok off irSpec hreloc hP
      exact ⟨abiSpec, h1, h2, h3, by simpa [LinkPlacement.callTargetAddend, LinkPlacement.callTarget] using habi⟩)
    hself harg hret hndef hsret
theorem calleeEntryOk_abi_sret_target {symId : SymId} {target : TargetRef} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} (hsig : symSigs[symId]? = some (target, argCount, retCount))
    (hnoVen : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = target → pl.veneerAt atom.id r.offset = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpecSret argCount retCount abiSpec ∧ OnlyArgsRetsSret argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.targetBase target) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hndef : pl.isUndefWeakTarget target = false := by first | rfl | decide)
    (hsret : sretSyms.contains symId = true := by decide)
    (hz : isZeroOffTarget target = true := by rfl) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_sret_atTarget hsig
    (fun _ irSpec hreloc hP => by
      obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok irSpec hP
      exact ⟨abiSpec, h1, h2, h3, by rw [callTarget_eq_targetBase_of_noVeneers hnoVen hreloc]; exact habi⟩)
    (fun _ irSpec htgt _ hP => by
      obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok irSpec hP
      exact ⟨abiSpec, h1, h2, h3, by rw [htgt] at habi; simpa [LinkPlacement.targetBase] using habi⟩)
    harg hret hndef hsret hz
theorem calleeEntryOk_abi_sret {symId : SymId} {symName : String} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} (hsig : symSigs[symId]? = some (.sym symName false, argCount, retCount))
    (hnoVen : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = .sym symName false → pl.veneerAt atom.id r.offset = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpecSret argCount retCount abiSpec ∧ OnlyArgsRetsSret argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.symAddr symName) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hsret : sretSyms.contains symId = true := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_sret_target hsig hnoVen hok harg hret rfl hsret
theorem calleeEntryOk_abi_sret_atom {symId : SymId} {calleeId : AtomId} {argCount retCount : Nat}
    {P : IRCallSpec → Prop} (hsig : symSigs[symId]? = some (.atom calleeId 0, argCount, retCount))
    (hnoVen : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = .atom calleeId 0 → pl.veneerAt atom.id r.offset = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpecSret argCount retCount abiSpec ∧ OnlyArgsRetsSret argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.atomAddr calleeId) ctx abiSpec flavor)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hsret : sretSyms.contains symId = true := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_sret_target hsig hnoVen (fun irSpec hP => by
    obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok irSpec hP
    exact ⟨abiSpec, h1, h2, h3, by simpa [LinkPlacement.targetBase] using habi⟩) harg hret rfl hsret
/-- Offset-list-filtered variant of `calleeEntryOk_abi_sret_target`. -/
theorem calleeEntryOk_abi_sret_target_atOffsets {symId : SymId} {target : TargetRef}
    {argCount retCount : Nat} {P : IRCallSpec → Prop} (offs : List Nat)
    (hsig : symSigs[symId]? = some (target, argCount, retCount))
    (hnoVen : ∀ off ∈ offs, pl.veneerAt atom.id off = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpecSret argCount retCount abiSpec ∧ OnlyArgsRetsSret argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.targetBase target) ctx abiSpec flavor)
    (hrelocs : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = target →
      r.offset ∈ offs := by decide)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hndef : pl.isUndefWeakTarget target = false := by first | rfl | decide)
    (hsret : sretSyms.contains symId = true := by decide)
    (hz : isZeroOffTarget target = true := by rfl) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_sret_target hsig (fun r hr hkind htgt => hnoVen r.offset (hrelocs r hr hkind htgt))
    hok harg hret hndef hsret hz
/-- Offset-list-filtered variant of `calleeEntryOk_abi_sret` for `.sym symName false` callees. -/
theorem calleeEntryOk_abi_sret_atOffsets {symId : SymId} {symName : String}
    {argCount retCount : Nat} {P : IRCallSpec → Prop} (offs : List Nat)
    (hsig : symSigs[symId]? = some (.sym symName false, argCount, retCount))
    (hnoVen : ∀ off ∈ offs, pl.veneerAt atom.id off = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpecSret argCount retCount abiSpec ∧ OnlyArgsRetsSret argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.symAddr symName) ctx abiSpec flavor)
    (hrelocs : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = .sym symName false →
      r.offset ∈ offs := by decide)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hsret : sretSyms.contains symId = true := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_sret_target_atOffsets offs hsig hnoVen hok hrelocs harg hret rfl hsret
/-- Offset-list-filtered variant of `calleeEntryOk_abi_sret_atom` for `.atom calleeId 0` callees. -/
theorem calleeEntryOk_abi_sret_atom_atOffsets {symId : SymId} {calleeId : AtomId}
    {argCount retCount : Nat} {P : IRCallSpec → Prop} (offs : List Nat)
    (hsig : symSigs[symId]? = some (.atom calleeId 0, argCount, retCount))
    (hnoVen : ∀ off ∈ offs, pl.veneerAt atom.id off = none)
    (hok : ∀ irSpec, P irSpec → ∃ abiSpec : AbiSpec,
      irSpec = abiCallSpecSret argCount retCount abiSpec ∧ OnlyArgsRetsSret argCount retCount abiSpec ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧ AbiCallOk onExit (pl.atomAddr calleeId) ctx abiSpec flavor)
    (hrelocs : ∀ r ∈ atom.relocs, (r.kind = .call26 ∨ r.kind = .jump26) → r.target = .atom calleeId 0 →
      r.offset ∈ offs := by decide)
    (harg : argCount ≤ 8 := by decide) (hret : retCount ≤ 2 := by decide)
    (hsret : sretSyms.contains symId = true := by decide) :
    CalleeEntryOk onExit atom pl ctx maxCalleeStack symSigs symId P sretSyms flavor :=
  calleeEntryOk_abi_sret_target_atOffsets offs hsig hnoVen
    (fun irSpec hP => by
      obtain ⟨abiSpec, h1, h2, h3, habi⟩ := hok irSpec hP
      exact ⟨abiSpec, h1, h2, h3, by simpa [LinkPlacement.targetBase] using habi⟩)
    hrelocs harg hret rfl hsret
end SretCalleeBuilders

section SretEntryUnpack
variable {fn : IRFn} {callees : CalleeEnv} {s : AbiSpec} {retCount : Nat}

private theorem irFnOkWith_abiSret_general {inv : (AllocaId → BitVec 64) → Prop} {argCount : Nat}
    (h : ∀ ab (sret : BitVec 64) (rest : List Val), inv ab → rest.length = argCount →
      (∀ v ∈ rest, ∃ x : BitVec 64, v = .i64 x) →
      IRReaches fn callees ab
        (fun rv => abiCallPostSret s (.i64 sret :: rest) retCount rv ∗ allocasUninit ab fn.allocas 0)
        fn.entry (.i64 sret :: rest)
        (abiCallPreSret s argCount (.i64 sret :: rest) ∗ allocasUninit ab fn.allocas 0)
        (tailPost := match fn.allocas with
          | [] => fun rv => abiCallPostSret s (.i64 sret :: rest) retCount rv ∗ allocasUninit ab [] 0
          | _ => abiCallPostSret s (.i64 sret :: rest) retCount)) :
    IRFnOkWith inv fn callees (abiCallSpecSret argCount retCount s) := fun ab args hinv => by
  cases args with
  | nil =>
    change IRReaches fn callees ab _ fn.entry [] (⌜False⌝ ∗ _) _
    exact IRReaches.pure_left False.elim
  | cons v rest =>
    cases v with
    | i64 sret =>
      cases hp : packArgsAux { x8 := sret } 0 argCount rest with
      | none =>
        change IRReaches fn callees ab _ fn.entry (.i64 sret :: rest)
          (Option.elim (packArgsAux { x8 := sret } 0 argCount rest) ⌜False⌝ s.pre ∗ _) _
        rw [hp]; exact IRReaches.pure_left False.elim
      | some _ =>
        obtain ⟨hl, hall⟩ := packArgsAux_eq_some hp
        exact h ab sret rest hinv hl hall
    | i32 _ | v128 _ | flags _ =>
      change IRReaches fn callees ab _ fn.entry (_ :: rest) (⌜False⌝ ∗ _) _
      exact IRReaches.pure_left False.elim

private theorem irFnOk_abiSret_general {argCount : Nat}
    (h : ∀ ab (sret : BitVec 64) (rest : List Val), rest.length = argCount →
      (∀ v ∈ rest, ∃ x : BitVec 64, v = .i64 x) →
      IRReaches fn callees ab
        (fun rv => abiCallPostSret s (.i64 sret :: rest) retCount rv ∗ allocasUninit ab fn.allocas 0)
        fn.entry (.i64 sret :: rest)
        (abiCallPreSret s argCount (.i64 sret :: rest) ∗ allocasUninit ab fn.allocas 0)
        (tailPost := match fn.allocas with
          | [] => fun rv => abiCallPostSret s (.i64 sret :: rest) retCount rv ∗ allocasUninit ab [] 0
          | _ => abiCallPostSret s (.i64 sret :: rest) retCount)) :
    IRFnOk fn callees (abiCallSpecSret argCount retCount s) := fun ab args =>
  irFnOkWith_abiSret_general (inv := fun _ => True) (fun ab sret rest _ hl hall => h ab sret rest hl hall) ab args trivial

theorem irFnOk_abiSret0 (h : ∀ ab sret, IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret] (s.pre { x8 := sret } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret] retCount)) :
    IRFnOk fn callees (abiCallSpecSret 0 retCount s) :=
  irFnOk_abiSret_general fun ab sret rest hl _ => by cases rest with | nil => exact h ab sret | cons _ _ => simp at hl
theorem irFnOk_abiSret1 (h : ∀ ab sret a0, IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0] (s.pre { x8 := sret, x0 := a0 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0] retCount)) :
    IRFnOk fn callees (abiCallSpecSret 1 retCount s) :=
  irFnOk_abiSret_general fun ab sret rest hl ha => by
    rcases rest with _ | ⟨v0, _ | _⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); exact h ab sret a0
theorem irFnOk_abiSret2 (h : ∀ ab sret a0 a1, IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1] (s.pre { x8 := sret, x0 := a0, x1 := a1 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount)) :
    IRFnOk fn callees (abiCallSpecSret 2 retCount s) :=
  irFnOk_abiSret_general fun ab sret rest hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | _⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); exact h ab sret a0 a1
theorem irFnOk_abiSret3 (h : ∀ ab sret a0 a1 a2, IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount)) :
    IRFnOk fn callees (abiCallSpecSret 3 retCount s) :=
  irFnOk_abiSret_general fun ab sret rest hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | _⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); exact h ab sret a0 a1 a2
theorem irFnOk_abiSret4 (h : ∀ ab sret a0 a1 a2 a3, IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount)) :
    IRFnOk fn callees (abiCallSpecSret 4 retCount s) :=
  irFnOk_abiSret_general fun ab sret rest hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | _⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); exact h ab sret a0 a1 a2 a3
theorem irFnOk_abiSret5 (h : ∀ ab sret a0 a1 a2 a3 a4, IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount)) :
    IRFnOk fn callees (abiCallSpecSret 5 retCount s) :=
  irFnOk_abiSret_general fun ab sret rest hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | _⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); exact h ab sret a0 a1 a2 a3 a4
theorem irFnOk_abiSret6 (h : ∀ ab sret a0 a1 a2 a3 a4 a5, IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount)) :
    IRFnOk fn callees (abiCallSpecSret 6 retCount s) :=
  irFnOk_abiSret_general fun ab sret rest hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | _⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); exact h ab sret a0 a1 a2 a3 a4 a5
theorem irFnOk_abiSret7 (h : ∀ ab sret a0 a1 a2 a3 a4 a5 a6, IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount)) :
    IRFnOk fn callees (abiCallSpecSret 7 retCount s) :=
  irFnOk_abiSret_general fun ab sret rest hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | _⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); obtain ⟨a6, rfl⟩ := ha v6 (by simp); exact h ab sret a0 a1 a2 a3 a4 a5 a6
theorem irFnOk_abiSret8 (h : ∀ ab sret a0 a1 a2 a3 a4 a5 a6 a7, IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount)) :
    IRFnOk fn callees (abiCallSpecSret 8 retCount s) :=
  irFnOk_abiSret_general fun ab sret rest hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | ⟨v7, _ | _⟩⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); obtain ⟨a6, rfl⟩ := ha v6 (by simp); obtain ⟨a7, rfl⟩ := ha v7 (by simp); exact h ab sret a0 a1 a2 a3 a4 a5 a6 a7

theorem irFnOkAlloca_abiSret0 (h : ∀ ab sret, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret] (s.pre { x8 := sret } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpecSret 0 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl _ => by cases rest with | nil => exact h ab sret hab | cons _ _ => simp at hl
theorem irFnOkAlloca_abiSret1 (h : ∀ ab sret a0, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0] (s.pre { x8 := sret, x0 := a0 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpecSret 1 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | _⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); exact h ab sret a0 hab
theorem irFnOkAlloca_abiSret2 (h : ∀ ab sret a0 a1, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1] (s.pre { x8 := sret, x0 := a0, x1 := a1 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpecSret 2 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | _⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); exact h ab sret a0 a1 hab
theorem irFnOkAlloca_abiSret3 (h : ∀ ab sret a0 a1 a2, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpecSret 3 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | _⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); exact h ab sret a0 a1 a2 hab
theorem irFnOkAlloca_abiSret4 (h : ∀ ab sret a0 a1 a2 a3, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpecSret 4 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | _⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); exact h ab sret a0 a1 a2 a3 hab
theorem irFnOkAlloca_abiSret5 (h : ∀ ab sret a0 a1 a2 a3 a4, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpecSret 5 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | _⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); exact h ab sret a0 a1 a2 a3 a4 hab
theorem irFnOkAlloca_abiSret6 (h : ∀ ab sret a0 a1 a2 a3 a4 a5, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpecSret 6 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | _⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); exact h ab sret a0 a1 a2 a3 a4 a5 hab
theorem irFnOkAlloca_abiSret7 (h : ∀ ab sret a0 a1 a2 a3 a4 a5 a6, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpecSret 7 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | _⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); obtain ⟨a6, rfl⟩ := ha v6 (by simp); exact h ab sret a0 a1 a2 a3 a4 a5 a6 hab
theorem irFnOkAlloca_abiSret8 (h : ∀ ab sret a0 a1 a2 a3 a4 a5 a6 a7, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount)) :
    IRFnOkAlloca fn callees (abiCallSpecSret 8 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | ⟨v7, _ | _⟩⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); obtain ⟨a6, rfl⟩ := ha v6 (by simp); obtain ⟨a7, rfl⟩ := ha v7 (by simp); exact h ab sret a0 a1 a2 a3 a4 a5 a6 a7 hab

private theorem irFnOkAllocaCtx_abiSret_general {ctx : SepProp} {argCount : Nat}
    (h : ∀ ab (sret : BitVec 64) (rest : List Val), AllocaBaseOk fn.allocas ab → rest.length = argCount →
      (∀ v ∈ rest, ∃ x : BitVec 64, v = .i64 x) →
      IRReaches fn callees ab
        (fun rv => abiCallPostSret s (.i64 sret :: rest) retCount rv ∗ allocasUninit ab fn.allocas 0)
        fn.entry (.i64 sret :: rest)
        (ctx ∗ abiCallPreSret s argCount (.i64 sret :: rest) ∗ allocasUninit ab fn.allocas 0)
        (tailPost := match fn.allocas with
          | [] => fun rv => abiCallPostSret s (.i64 sret :: rest) retCount rv ∗ allocasUninit ab [] 0
          | _ => abiCallPostSret s (.i64 sret :: rest) retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpecSret argCount retCount s) := fun ab args hab => by
  cases args with
  | nil =>
    change IRReaches fn callees ab _ fn.entry [] ((ctx ∗ ⌜False⌝) ∗ allocasUninit ab fn.allocas 0) _
    exact IRReaches.conseq (Entails.of_eq (by sep_perm))
      (IRReaches.pure_left (P := ctx ∗ allocasUninit ab fn.allocas 0) False.elim)
  | cons v rest =>
    cases v with
    | i64 sret =>
      cases hp : packArgsAux { x8 := sret } 0 argCount rest with
      | none =>
        change IRReaches fn callees ab _ fn.entry (.i64 sret :: rest)
          ((ctx ∗ Option.elim (packArgsAux { x8 := sret } 0 argCount rest) ⌜False⌝ s.pre) ∗ allocasUninit ab fn.allocas 0) _
        rw [hp]
        change IRReaches fn callees ab _ fn.entry (.i64 sret :: rest) ((ctx ∗ ⌜False⌝) ∗ allocasUninit ab fn.allocas 0) _
        exact IRReaches.conseq (Entails.of_eq (by sep_perm))
          (IRReaches.pure_left (P := ctx ∗ allocasUninit ab fn.allocas 0) False.elim)
      | some _ =>
        obtain ⟨hl, hall⟩ := packArgsAux_eq_some hp
        change IRReaches fn callees ab _ fn.entry (.i64 sret :: rest)
          ((ctx ∗ abiCallPreSret s argCount (.i64 sret :: rest)) ∗ allocasUninit ab fn.allocas 0) _
        exact IRReaches.conseq (Entails.of_eq (by sep_perm)) (h ab sret rest hab hl hall)
    | i32 _ | v128 _ | flags _ =>
      change IRReaches fn callees ab _ fn.entry (_ :: rest) ((ctx ∗ ⌜False⌝) ∗ allocasUninit ab fn.allocas 0) _
      exact IRReaches.conseq (Entails.of_eq (by sep_perm))
        (IRReaches.pure_left (P := ctx ∗ allocasUninit ab fn.allocas 0) False.elim)

theorem irFnOkAllocaCtx_abiSret0 {ctx : SepProp} (h : ∀ ab sret, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret] (ctx ∗ s.pre { x8 := sret } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpecSret 0 retCount s) :=
  irFnOkAllocaCtx_abiSret_general fun ab sret rest hab hl _ => by cases rest with | nil => exact h ab sret hab | cons _ _ => simp at hl
theorem irFnOkAllocaCtx_abiSret1 {ctx : SepProp} (h : ∀ ab sret a0, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0] (ctx ∗ s.pre { x8 := sret, x0 := a0 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpecSret 1 retCount s) :=
  irFnOkAllocaCtx_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | _⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); exact h ab sret a0 hab
theorem irFnOkAllocaCtx_abiSret2 {ctx : SepProp} (h : ∀ ab sret a0 a1, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1] (ctx ∗ s.pre { x8 := sret, x0 := a0, x1 := a1 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpecSret 2 retCount s) :=
  irFnOkAllocaCtx_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | _⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); exact h ab sret a0 a1 hab
theorem irFnOkAllocaCtx_abiSret3 {ctx : SepProp} (h : ∀ ab sret a0 a1 a2, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2] (ctx ∗ s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpecSret 3 retCount s) :=
  irFnOkAllocaCtx_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | _⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); exact h ab sret a0 a1 a2 hab
theorem irFnOkAllocaCtx_abiSret4 {ctx : SepProp} (h : ∀ ab sret a0 a1 a2 a3, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] (ctx ∗ s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpecSret 4 retCount s) :=
  irFnOkAllocaCtx_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | _⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); exact h ab sret a0 a1 a2 a3 hab
theorem irFnOkAllocaCtx_abiSret5 {ctx : SepProp} (h : ∀ ab sret a0 a1 a2 a3 a4, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] (ctx ∗ s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpecSret 5 retCount s) :=
  irFnOkAllocaCtx_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | _⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); exact h ab sret a0 a1 a2 a3 a4 hab
theorem irFnOkAllocaCtx_abiSret6 {ctx : SepProp} (h : ∀ ab sret a0 a1 a2 a3 a4 a5, AllocaBaseOk fn.allocas ab →
      IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] (ctx ∗ s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount)) :
    IRFnOkAllocaCtx ctx fn callees (abiCallSpecSret 6 retCount s) :=
  irFnOkAllocaCtx_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | _⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); exact h ab sret a0 a1 a2 a3 a4 a5 hab
end SretEntryUnpack

theorem fnAbiBridge_of_only_sret {hints : FnHints} {entryBin : FnBlockInHint} {abiSpec : AbiSpec}
    {argCount retCount : Nat} {flavor : AbiFlavor}
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec) (hret : retCount ≤ 2 := by decide) :
    FnAbiBridge hints entryBin (abiCallSpecSret argCount retCount abiSpec) abiSpec flavor := by
  refine ⟨hstack, fun rb0 => ?_, fun rb0 rb' args retVals _ hargs hretM => ?_⟩
  · refine Entails.trans ?_ (sepExists_intro _ (readCallArgValsSret rb0 argCount))
    refine sepPure_intro (by rw [hlocs]; exact valsMatchEntryLocs_sret_self argCount rb0) ?_
    change abiSpec.pre rb0 ⊢ abiCallPreSret abiSpec argCount (readCallArgValsSret rb0 argCount)
    rw [abiCallPreSret_read, honly.pre_eq]; exact Entails.rfl
  · rw [hlocs] at hargs; rw [hrets] at hretM; rw [valsMatchEntryLocs_sret_eq hargs, valsMatchRetRegs_eq hret hretM]
    change abiCallPostSret abiSpec (readCallArgValsSret rb0 argCount) retCount (readCallRetVals rb' retCount) ⊢ abiSpec.post rb0 rb'
    rw [abiCallPostSret_read hret, honly.post_eq]; exact Entails.rfl
theorem liftFnAtom_abi_sret_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpecSret argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound atom m hints fn callees (abiCallSpecSret argCount retCount abiSpec) abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees (fnAbiBridge_of_only_sret hlocs hrets hstack honly hret) hok hcallAddr
theorem liftFnAtom_abi_sret_sound_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAlloca fn callees (abiCallSpecSret argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound_alloca atom m hints fn callees (abiCallSpecSret argCount retCount abiSpec) abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees (fnAbiBridge_of_only_sret hlocs hrets hstack honly hret) hok halign hnonnull hcallAddr
theorem liftFnAtom_abi_sret_sound_alloca_bounds
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaBounds fn callees (abiCallSpecSret argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound_alloca_bounds atom m hints fn callees (abiCallSpecSret argCount retCount abiSpec) abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees (fnAbiBridge_of_only_sret hlocs hrets hstack honly hret) hok hnonnull hcallAddr
theorem liftFnAtom_abi_sret_sound_withMaxCalleeStack
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpecSret argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sret_sound atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx (checkFnDecompiled_withMaxCalleeStack mcs hdec)
    (allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hlocs hrets hstack honly hcallees hok hret hcallAddr
theorem liftFnAtom_abi_sret_sound_withMaxCalleeStack_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAlloca fn callees (abiCallSpecSret argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sret_sound_alloca atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx (checkFnDecompiled_withMaxCalleeStack mcs hdec)
    (allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hlocs hrets hstack honly hcallees hok hret halign hnonnull hcallAddr
theorem liftFnAtom_abi_sret_sound_withMaxCalleeStack_alloca_bounds
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaBounds fn callees (abiCallSpecSret argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sret_sound_alloca_bounds atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx (checkFnDecompiled_withMaxCalleeStack mcs hdec)
    (allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hlocs hrets hstack honly hcallees hok hret hnonnull hcallAddr

private theorem irFnOkAlloca_abiCallSpecSret_ctx
    {ctx : SepProp} {fn : IRFn} {callees : CalleeEnv} {argCount retCount : Nat} {abiSpec : AbiSpec}
    (hok : IRFnOkAllocaCtx ctx fn callees (abiCallSpecSret argCount retCount abiSpec)) :
    IRFnOkAlloca fn callees
      (abiCallSpecSret argCount retCount
        { stackNeed := abiSpec.stackNeed, pre := fun rb => ctx ∗ abiSpec.pre rb, post := abiSpec.post }) := by
  intro ab args hab
  have h := hok ab args hab
  cases hp : packArgsSret argCount args with
  | none =>
    change IRReaches fn callees ab _ fn.entry args
      (Option.elim (packArgsSret argCount args) ⌜False⌝ (fun rb => ctx ∗ abiSpec.pre rb) ∗ _) _
    rw [hp]; exact IRReaches.pure_left False.elim
  | some _ =>
    change IRReaches fn callees ab _ fn.entry args
      (Option.elim (packArgsSret argCount args) ⌜False⌝ (fun rb => ctx ∗ abiSpec.pre rb) ∗ _) _
    change IRReaches fn callees ab _ fn.entry args
      ((ctx ∗ Option.elim (packArgsSret argCount args) ⌜False⌝ abiSpec.pre) ∗ _) _ at h
    rw [hp] at h ⊢
    exact h
/-- Persistent-context variant of `liftFnAtom_abi_sret_sound_alloca` duplicating `ctx` into the
    `LowIR` precondition via `abiCallOk_conseq_ctx`. -/
theorem liftFnAtom_abi_sret_sound_alloca_ctx
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaCtx ctx fn callees (abiCallSpecSret argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  abiCallOk_conseq_ctx
    (spec := { stackNeed := abiSpec.stackNeed, pre := fun rb => ctx ∗ abiSpec.pre rb, post := abiSpec.post })
    (Nat.le_refl _) (fun _ => Entails.rfl) (fun _ _ => Entails.rfl)
    (liftFnAtom_abi_sret_sound_alloca atom m hints fn callees
      { stackNeed := abiSpec.stackNeed, pre := fun rb => ctx ∗ abiSpec.pre rb, post := abiSpec.post }
      argCount retCount hctx hdec hall64 hentryBin hlocs hrets hstack
      ⟨fun rb => congrArg (ctx ∗ ·) (honly.pre_eq rb), honly.post_eq⟩
      hcallees (irFnOkAlloca_abiCallSpecSret_ctx hok) hret halign hnonnull hcallAddr)
/-- Persistent-context `maxCalleeStack`-overriding variant of `liftFnAtom_abi_sret_sound_alloca_ctx`. -/
theorem liftFnAtom_abi_sret_sound_withMaxCalleeStack_alloca_ctx
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaCtx ctx fn callees (abiCallSpecSret argCount retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sret_sound_alloca_ctx atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx (checkFnDecompiled_withMaxCalleeStack mcs hdec)
    (allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hlocs hrets hstack honly hcallees hok hret halign hnonnull hcallAddr

/-! ## 6. General Mixed GPR (`x0..x8`) & FP/SIMD (`v0..v7`) Entry-Location ABI Bridge -/

/-- Whether every entry location in `locs` is either a GPR `.i64` or an FP/SIMD VReg `.v128`. -/
@[expose] def allValidEntryLocs : List (Loc × Ty) → Bool
  | [] => true
  | (.gpr _, .i64) :: rest => allValidEntryLocs rest
  | (.vreg _, .v128) :: rest => allValidEntryLocs rest
  | _ :: _ => false

/-- Read concrete entry `Val`s from `rb` matching `locs` (GPR `.i64` and FP/SIMD `.v128`). -/
@[expose] def readEntryLocVals (rb : MachineRegs) : List (Loc × Ty) → List Val
  | [] => []
  | (.gpr idx, .i64) :: rest => .i64 (rb.readReg64 (.gpr idx)) :: readEntryLocVals rb rest
  | (.vreg idx, .v128) :: rest => .v128 (rb.readVReg128 idx) :: readEntryLocVals rb rest
  | _ :: rest => readEntryLocVals rb rest

/-- Pack concrete entry `Val`s into a `MachineRegs` according to `locs`. -/
@[expose] def packEntryLocVals (rb : MachineRegs) : List (Loc × Ty) → List Val → Option MachineRegs
  | [], [] => some rb
  | (.gpr idx, .i64) :: rest, .i64 v :: vrest =>
      packEntryLocVals (rb.writeReg64 (.gpr idx) v) rest vrest
  | (.vreg idx, .v128) :: rest, .v128 v :: vrest =>
      packEntryLocVals (rb.writeVReg128 idx v) rest vrest
  | _, _ => none

@[expose] def regsOfEntryLocVals (locs : List (Loc × Ty)) (args : List Val) : MachineRegs :=
  (packEntryLocVals {} locs args).getD {}

@[expose] def abiCallPreLocs (s : AbiSpec) (locs : List (Loc × Ty)) (args : List Val) : SepProp :=
  Option.elim (packEntryLocVals {} locs args) ⌜False⌝ s.pre

@[expose] def abiCallPostLocs (s : AbiSpec) (locs : List (Loc × Ty)) (args : List Val) :
    Nat → List Val → SepProp
  | 0, [] => s.post (regsOfEntryLocVals locs args) {}
  | 1, [.i64 r0] => s.post (regsOfEntryLocVals locs args) { x0 := r0 }
  | 2, [.i64 r0, .i64 r1] => s.post (regsOfEntryLocVals locs args) { x0 := r0, x1 := r1 }
  | _, _ => ⌜False⌝

/-- Lift a `Carbon.AbiSpec` with arbitrary GPR (`x0..x8`) and FP/SIMD (`v0..v7`) entry locations
    into `IRCallSpec`. -/
@[expose] def abiCallSpecLocs (locs : List (Loc × Ty)) (retCount : Nat) (s : AbiSpec) : IRCallSpec :=
  { pre := abiCallPreLocs s locs, post := fun args rv => abiCallPostLocs s locs args retCount rv }

theorem valsMatchEntryLocs_read_self {locs : List (Loc × Ty)} (hvalid : allValidEntryLocs locs = true)
    (rb : MachineRegs) :
    valsMatchEntryLocs rb locs (readEntryLocVals rb locs) := by
  induction locs with
  | nil => trivial
  | cons p rest ih =>
    rcases p with ⟨loc, ty⟩
    cases loc <;> cases ty <;> try simp [allValidEntryLocs] at hvalid
    · exact ⟨rfl, ih hvalid⟩
    · exact ⟨rfl, ih hvalid⟩

theorem valsMatchEntryLocs_read_eq {rb : MachineRegs} :
    ∀ {locs : List (Loc × Ty)} {args : List Val},
      valsMatchEntryLocs rb locs args → args = readEntryLocVals rb locs
  | [], [], _ => rfl
  | (.gpr _, .i64) :: rest, .i64 _ :: vrest, ⟨hv, hr⟩ => by
      rw [← hv, valsMatchEntryLocs_read_eq hr]; rfl
  | (.vreg _, .v128) :: rest, .v128 _ :: vrest, ⟨hv, hr⟩ => by
      rw [← hv, valsMatchEntryLocs_read_eq hr]; rfl
  | [], _ :: _, h => False.elim h
  | (.slot _, _) :: _, _, h => False.elim h
  | (.gpr _, .i32) :: _, _, h | (.gpr _, .v128) :: _, _, h | (.gpr _, .flags) :: _, _, h => False.elim h
  | (.gpr _, .i64) :: _, [], h | (.gpr _, .i64) :: _, .i32 _ :: _, h
  | (.gpr _, .i64) :: _, .v128 _ :: _, h | (.gpr _, .i64) :: _, .flags _ :: _, h => False.elim h
  | (.vreg _, .i32) :: _, _, h | (.vreg _, .i64) :: _, _, h | (.vreg _, .flags) :: _, _, h => False.elim h
  | (.vreg _, .v128) :: _, [], h | (.vreg _, .v128) :: _, .i32 _ :: _, h
  | (.vreg _, .v128) :: _, .i64 _ :: _, h | (.vreg _, .v128) :: _, .flags _ :: _, h => False.elim h

private theorem packEntryLocVals_read {locs : List (Loc × Ty)} (hvalid : allValidEntryLocs locs = true)
    (rb0 : MachineRegs) :
    ∀ rb : MachineRegs, ∃ out, packEntryLocVals rb locs (readEntryLocVals rb0 locs) = some out := by
  induction locs with
  | nil => intro rb; exact ⟨rb, rfl⟩
  | cons p rest ih =>
    intro rb
    rcases p with ⟨loc, ty⟩
    cases loc <;> cases ty <;> try simp [allValidEntryLocs] at hvalid
    · exact ih hvalid _
    · exact ih hvalid _

private theorem abiCallPreLocs_read {locs : List (Loc × Ty)} (hvalid : allValidEntryLocs locs = true)
    (s : AbiSpec) (rb : MachineRegs) :
    abiCallPreLocs s locs (readEntryLocVals rb locs) = s.pre (regsOfEntryLocVals locs (readEntryLocVals rb locs)) := by
  obtain ⟨out, hout⟩ := packEntryLocVals_read hvalid rb {}
  simp only [abiCallPreLocs, regsOfEntryLocVals, hout]; rfl

private theorem abiCallPostLocs_read {r : Nat} (hr : r ≤ 2) (s : AbiSpec) (locs : List (Loc × Ty))
    (args : List Val) (rb' : MachineRegs) :
    abiCallPostLocs s locs args r (readCallRetVals rb' r) =
      s.post (regsOfEntryLocVals locs args) (regsOfRets (readCallRetVals rb' r)) := by
  match r with | 0 | 1 | 2 => rfl | _ + 3 => omega

/-- Witness that `s` inspects only the entry locations `locs` (including FP/SIMD `v0..v7`) and
    `x0..x(retCount-1)`. -/
structure OnlyEntryLocsRets (locs : List (Loc × Ty)) (retCount : Nat) (s : AbiSpec) : Prop where
  pre_eq : ∀ rb : MachineRegs, s.pre (regsOfEntryLocVals locs (readEntryLocVals rb locs)) = s.pre rb := by
    intro _; rfl
  post_eq : ∀ rb rb' : MachineRegs,
    s.post (regsOfEntryLocVals locs (readEntryLocVals rb locs)) (regsOfRets (readCallRetVals rb' retCount)) =
      s.post rb rb' := by intro _ _; rfl

theorem fnAbiBridge_of_only_locs {hints : FnHints} {entryBin : FnBlockInHint} {abiSpec : AbiSpec}
    {locs : List (Loc × Ty)} {retCount : Nat} {flavor : AbiFlavor}
    (hlocs : entryBin.ssaLocs = locs) (hvalid : allValidEntryLocs locs = true := by decide)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyEntryLocsRets locs retCount abiSpec) (hret : retCount ≤ 2 := by decide) :
    FnAbiBridge hints entryBin (abiCallSpecLocs locs retCount abiSpec) abiSpec flavor := by
  refine ⟨hstack, fun rb0 => ?_, fun rb0 rb' args retVals _ hargs hretM => ?_⟩
  · refine Entails.trans ?_ (sepExists_intro _ (readEntryLocVals rb0 locs))
    refine sepPure_intro (by rw [hlocs]; exact valsMatchEntryLocs_read_self hvalid rb0) ?_
    change abiSpec.pre rb0 ⊢ abiCallPreLocs abiSpec locs (readEntryLocVals rb0 locs)
    rw [abiCallPreLocs_read hvalid, honly.pre_eq]; exact Entails.rfl
  · rw [hlocs] at hargs; rw [hrets] at hretM
    rw [valsMatchEntryLocs_read_eq hargs, valsMatchRetRegs_eq hret hretM]
    change abiCallPostLocs abiSpec locs (readEntryLocVals rb0 locs) retCount (readCallRetVals rb' retCount) ⊢
      abiSpec.post rb0 rb'
    rw [abiCallPostLocs_read hret, honly.post_eq]; exact Entails.rfl

theorem liftFnAtom_abi_locs_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
    (locs : List (Loc × Ty)) (retCount : Nat) {entryBin : FnBlockInHint}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = locs) (hvalid : allValidEntryLocs locs = true := by decide)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyEntryLocsRets locs retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpecLocs locs retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound atom m hints fn callees (abiCallSpecLocs locs retCount abiSpec) abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees (fnAbiBridge_of_only_locs hlocs hvalid hrets hstack honly hret) hok hcallAddr

theorem liftFnAtom_abi_locs_sound_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
    (locs : List (Loc × Ty)) (retCount : Nat) {entryBin : FnBlockInHint}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = locs) (hvalid : allValidEntryLocs locs = true := by decide)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyEntryLocsRets locs retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAlloca fn callees (abiCallSpecLocs locs retCount abiSpec)) (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound_alloca atom m hints fn callees (abiCallSpecLocs locs retCount abiSpec) abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees (fnAbiBridge_of_only_locs hlocs hvalid hrets hstack honly hret) hok halign hnonnull hcallAddr

/-! ## 7. `abiCallPreLocs` / `abiCallPostLocs` Unfolding & Projection Lemmas -/

theorem packEntryLocVals_nil (rb : MachineRegs) : packEntryLocVals rb [] [] = some rb := rfl
theorem packEntryLocVals_cons_gpr (rb : MachineRegs) (idx : BitVec 5) (rest : List (Loc × Ty))
    (v : BitVec 64) (vrest : List Val) :
    packEntryLocVals rb ((.gpr idx, .i64) :: rest) (.i64 v :: vrest) =
      packEntryLocVals (rb.writeReg64 (.gpr idx) v) rest vrest := rfl
theorem packEntryLocVals_cons_vreg (rb : MachineRegs) (idx : BitVec 5) (rest : List (Loc × Ty))
    (v : BitVec 128) (vrest : List Val) :
    packEntryLocVals rb ((.vreg idx, .v128) :: rest) (.v128 v :: vrest) =
      packEntryLocVals (rb.writeVReg128 idx v) rest vrest := rfl

private theorem packEntryLocVals_range_aux :
    ∀ (n i : Nat) (rb : MachineRegs) (args : List Val),
      packEntryLocVals rb ((List.range n).map fun k => (.gpr (BitVec.ofNat 5 (i + k)), .i64)) args =
        packArgsAux rb i n args
  | 0, _, _, [] => rfl
  | 0, _, _, _ :: _ => rfl
  | _ + 1, _, _, [] => by rw [List.range_succ_eq_map, List.map_cons]; rfl
  | n + 1, i, rb, .i64 v :: rest => by
      rw [List.range_succ_eq_map, List.map_cons, List.map_map]
      have hmap : ((fun k => (Loc.gpr (BitVec.ofNat 5 (i + k)), Ty.i64)) ∘ Nat.succ) =
          (fun k => (Loc.gpr (BitVec.ofNat 5 (i + 1 + k)), Ty.i64)) := by
        funext k; simp only [Function.comp_def, Nat.add_assoc, Nat.add_comm 1]
      rw [hmap]
      simpa [packEntryLocVals, packArgsAux] using
        packEntryLocVals_range_aux n (i + 1) (rb.writeReg64 (.gpr (BitVec.ofNat 5 i)) v) rest
  | _ + 1, _, _, .i32 _ :: _ => by rw [List.range_succ_eq_map, List.map_cons]; rfl
  | _ + 1, _, _, .v128 _ :: _ => by rw [List.range_succ_eq_map, List.map_cons]; rfl
  | _ + 1, _, _, .flags _ :: _ => by rw [List.range_succ_eq_map, List.map_cons]; rfl

theorem packEntryLocVals_abiEntryLocs (rb : MachineRegs) (n : Nat) (args : List Val) :
    packEntryLocVals rb (abiEntryLocs n) args = packArgsAux rb 0 n args := by
  simpa [abiEntryLocs] using packEntryLocVals_range_aux n 0 rb args

theorem packEntryLocVals_sret (n : Nat) (args : List Val) :
    packEntryLocVals {} (abiEntryLocsSret n) args = packArgsSret n args := by
  cases args with
  | nil => rfl
  | cons v rest =>
    cases v with
    | i64 sret =>
      dsimp only [abiEntryLocsSret, packEntryLocVals, packArgsSret]
      exact packEntryLocVals_abiEntryLocs { x8 := sret } n rest
    | i32 _ | v128 _ | flags _ => rfl

theorem regsOfEntryLocVals_nil : regsOfEntryLocVals [] [] = {} := rfl
theorem regsOfEntryLocVals_of_pack {locs : List (Loc × Ty)} {args : List Val} {rb : MachineRegs}
    (hp : packEntryLocVals {} locs args = some rb) :
    regsOfEntryLocVals locs args = rb := by
  simp [regsOfEntryLocVals, hp]
theorem regsOfEntryLocVals_abiEntryLocs {n : Nat} {args : List Val} (hlen : args.length = n) :
    regsOfEntryLocVals (abiEntryLocs n) args = regsOfArgs args := by
  rw [regsOfArgs_eq_packArgsAux]
  simp only [regsOfEntryLocVals, packEntryLocVals_abiEntryLocs, hlen]
theorem regsOfEntryLocVals_sret {n : Nat} {args : List Val} (hlen : args.length = n + 1) :
    regsOfEntryLocVals (abiEntryLocsSret n) args = regsOfArgsSret args := by
  cases args with
  | nil => simp at hlen
  | cons v rest =>
    have hrlen : rest.length = n := by simpa using hlen
    cases v with
    | i64 sret =>
      rw [regsOfArgsSret_eq_packArgsAux]
      simp only [regsOfEntryLocVals, packEntryLocVals_sret, packArgsSret, hrlen]
    | i32 _ | v128 _ | flags _ =>
      simp [regsOfEntryLocVals, regsOfArgsSret, packEntryLocVals_sret, packArgsSret]

theorem abiCallPreLocs_nil (s : AbiSpec) : abiCallPreLocs s [] [] = s.pre {} := rfl
theorem abiCallPreLocs_cons (s : AbiSpec) (loc : Loc) (ty : Ty) (rest : List (Loc × Ty))
    (v : Val) (vrest : List Val) :
    abiCallPreLocs s ((loc, ty) :: rest) (v :: vrest) =
      Option.elim (packEntryLocVals {} ((loc, ty) :: rest) (v :: vrest)) ⌜False⌝ s.pre := rfl
theorem abiCallPreLocs_cons_gpr (s : AbiSpec) (idx : BitVec 5) (rest : List (Loc × Ty))
    (v : BitVec 64) (vrest : List Val) :
    abiCallPreLocs s ((.gpr idx, .i64) :: rest) (.i64 v :: vrest) =
      Option.elim (packEntryLocVals (({} : MachineRegs).writeReg64 (.gpr idx) v) rest vrest) ⌜False⌝ s.pre := rfl
theorem abiCallPreLocs_cons_vreg (s : AbiSpec) (idx : BitVec 5) (rest : List (Loc × Ty))
    (v : BitVec 128) (vrest : List Val) :
    abiCallPreLocs s ((.vreg idx, .v128) :: rest) (.v128 v :: vrest) =
      Option.elim (packEntryLocVals (({} : MachineRegs).writeVReg128 idx v) rest vrest) ⌜False⌝ s.pre := rfl
theorem abiCallPreLocs_of_pack {s : AbiSpec} {locs : List (Loc × Ty)} {args : List Val} {rb : MachineRegs}
    (hp : packEntryLocVals {} locs args = some rb) :
    abiCallPreLocs s locs args = s.pre rb := by
  simp [abiCallPreLocs, hp]
theorem abiCallPreLocs_abiEntryLocs (s : AbiSpec) (n : Nat) (args : List Val) :
    abiCallPreLocs s (abiEntryLocs n) args = abiCallPre s n args := by
  simp only [abiCallPreLocs, abiCallPre, packEntryLocVals_abiEntryLocs]
theorem abiCallPreLocs_sret (s : AbiSpec) (n : Nat) (args : List Val) :
    abiCallPreLocs s (abiEntryLocsSret n) args = abiCallPreSret s n args := by
  simp only [abiCallPreLocs, abiCallPreSret, packEntryLocVals_sret]

@[simp] theorem abiCallPostLocs_0 (s : AbiSpec) (locs : List (Loc × Ty)) (args : List Val) :
    abiCallPostLocs s locs args 0 [] = s.post (regsOfEntryLocVals locs args) {} := rfl
@[simp] theorem abiCallPostLocs_1 (s : AbiSpec) (locs : List (Loc × Ty)) (args : List Val) (r0 : BitVec 64) :
    abiCallPostLocs s locs args 1 [.i64 r0] = s.post (regsOfEntryLocVals locs args) { x0 := r0 } := rfl
@[simp] theorem abiCallPostLocs_2 (s : AbiSpec) (locs : List (Loc × Ty)) (args : List Val) (r0 r1 : BitVec 64) :
    abiCallPostLocs s locs args 2 [.i64 r0, .i64 r1] = s.post (regsOfEntryLocVals locs args) { x0 := r0, x1 := r1 } := rfl
theorem abiCallPostLocs_nil (s : AbiSpec) (r : Nat) (rv : List Val) :
    abiCallPostLocs s [] [] r rv = abiCallPost s [] r rv := by
  cases r with
  | zero => cases rv <;> rfl
  | succ r1 =>
    cases r1 with
    | zero =>
      cases rv with
      | nil => rfl
      | cons v rest => cases v <;> cases rest <;> rfl
    | succ r2 =>
      cases r2 with
      | zero =>
        cases rv with
        | nil => rfl
        | cons v1 r1 =>
          cases v1 <;> cases r1 with
          | nil => rfl
          | cons v2 r2 => cases v2 <;> cases r2 <;> rfl
      | succ _ => rfl
theorem abiCallPostLocs_cons (s : AbiSpec) (loc : Loc) (ty : Ty) (rest : List (Loc × Ty))
    (v : Val) (vrest : List Val) (r : Nat) (rv : List Val) :
    abiCallPostLocs s ((loc, ty) :: rest) (v :: vrest) r rv =
      match r, rv with
      | 0, [] => s.post (regsOfEntryLocVals ((loc, ty) :: rest) (v :: vrest)) {}
      | 1, [.i64 r0] => s.post (regsOfEntryLocVals ((loc, ty) :: rest) (v :: vrest)) { x0 := r0 }
      | 2, [.i64 r0, .i64 r1] => s.post (regsOfEntryLocVals ((loc, ty) :: rest) (v :: vrest)) { x0 := r0, x1 := r1 }
      | _, _ => ⌜False⌝ := by
  cases r <;> rfl
theorem abiCallPostLocs_abiEntryLocs (s : AbiSpec) {n : Nat} (r : Nat) {args : List Val} (rv : List Val)
    (hlen : args.length = n) :
    abiCallPostLocs s (abiEntryLocs n) args r rv = abiCallPost s args r rv := by
  have hregs := regsOfEntryLocVals_abiEntryLocs hlen
  cases r with
  | zero => cases rv <;> simp [abiCallPostLocs, abiCallPost, hregs]
  | succ r1 =>
    cases r1 with
    | zero =>
      cases rv with
      | nil => rfl
      | cons v rest => cases v <;> cases rest <;> simp [abiCallPostLocs, abiCallPost, hregs]
    | succ r2 =>
      cases r2 with
      | zero =>
        cases rv with
        | nil => rfl
        | cons v1 rest1 =>
          cases v1 <;> cases rest1 with
          | nil => rfl
          | cons v2 rest2 => cases v2 <;> cases rest2 <;> simp [abiCallPostLocs, abiCallPost, hregs]
      | succ _ => rfl
theorem abiCallPostLocs_sret (s : AbiSpec) {n : Nat} (r : Nat) {args : List Val} (rv : List Val)
    (hlen : args.length = n + 1) :
    abiCallPostLocs s (abiEntryLocsSret n) args r rv = abiCallPostSret s args r rv := by
  have hregs := regsOfEntryLocVals_sret hlen
  cases r with
  | zero => cases rv <;> simp [abiCallPostLocs, abiCallPostSret, hregs]
  | succ r1 =>
    cases r1 with
    | zero =>
      cases rv with
      | nil => rfl
      | cons v rest => cases v <;> cases rest <;> simp [abiCallPostLocs, abiCallPostSret, hregs]
    | succ r2 =>
      cases r2 with
      | zero =>
        cases rv with
        | nil => rfl
        | cons v1 rest1 =>
          cases v1 <;> cases rest1 with
          | nil => rfl
          | cons v2 rest2 => cases v2 <;> cases rest2 <;> simp [abiCallPostLocs, abiCallPostSret, hregs]
      | succ _ => rfl

/-! ## Exact Mod-16 Per-Alloca `AbiBridge` Soundness & Polymorphic `IRFnOkWith` Intro Rules -/

section Mod16AndPolyIntro

variable {fn : IRFn} {callees : CalleeEnv} {retCount : Nat} {s : AbiSpec}
  {inv : (AllocaId → BitVec 64) → Prop}

theorem irFnOkWith_abi0 (h : ∀ ab, inv ab → IRReaches fn callees ab (fun rv => abiCallPost s [] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [] (s.pre {} ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpec 0 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl _ => by cases args with | nil => exact h ab hab | cons _ _ => simp at hl
theorem irFnOkWith_abi1 (h : ∀ ab a0, inv ab → IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0] (s.pre { x0 := a0 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpec 1 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | _⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); exact h ab a0 hab
theorem irFnOkWith_abi2 (h : ∀ ab a0 a1, inv ab → IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1] (s.pre { x0 := a0, x1 := a1 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpec 2 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | _⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); exact h ab a0 a1 hab
theorem irFnOkWith_abi3 (h : ∀ ab a0 a1 a2, inv ab → IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2] (s.pre { x0 := a0, x1 := a1, x2 := a2 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpec 3 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | _⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); exact h ab a0 a1 a2 hab
theorem irFnOkWith_abi4 (h : ∀ ab a0 a1 a2 a3, inv ab → IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpec 4 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | _⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); exact h ab a0 a1 a2 a3 hab
theorem irFnOkWith_abi5 (h : ∀ ab a0 a1 a2 a3 a4, inv ab → IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpec 5 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | _⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); exact h ab a0 a1 a2 a3 a4 hab
theorem irFnOkWith_abi6 (h : ∀ ab a0 a1 a2 a3 a4 a5, inv ab → IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpec 6 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | _⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); exact h ab a0 a1 a2 a3 a4 a5 hab
theorem irFnOkWith_abi7 (h : ∀ ab a0 a1 a2 a3 a4 a5 a6, inv ab → IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpec 7 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | _⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); obtain ⟨a6, rfl⟩ := ha v6 (by simp); exact h ab a0 a1 a2 a3 a4 a5 a6 hab
theorem irFnOkWith_abi8 (h : ∀ ab a0 a1 a2 a3 a4 a5 a6 a7, inv ab → IRReaches fn callees ab (fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] (s.pre { x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPost s [.i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpec 8 retCount s) :=
  irFnOkWith_abi_general fun ab args hab hl ha => by
    rcases args with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | ⟨v7, _ | _⟩⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); obtain ⟨a6, rfl⟩ := ha v6 (by simp); obtain ⟨a7, rfl⟩ := ha v7 (by simp); exact h ab a0 a1 a2 a3 a4 a5 a6 a7 hab

theorem irFnOkWith_abiSret0 (h : ∀ ab sret, inv ab → IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret] (s.pre { x8 := sret } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpecSret 0 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl _ => by cases rest with | nil => exact h ab sret hab | cons _ _ => simp at hl
theorem irFnOkWith_abiSret1 (h : ∀ ab sret a0, inv ab → IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0] (s.pre { x8 := sret, x0 := a0 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpecSret 1 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | _⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); exact h ab sret a0 hab
theorem irFnOkWith_abiSret2 (h : ∀ ab sret a0 a1, inv ab → IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1] (s.pre { x8 := sret, x0 := a0, x1 := a1 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpecSret 2 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | _⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); exact h ab sret a0 a1 hab
theorem irFnOkWith_abiSret3 (h : ∀ ab sret a0 a1 a2, inv ab → IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpecSret 3 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | _⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); exact h ab sret a0 a1 a2 hab
theorem irFnOkWith_abiSret4 (h : ∀ ab sret a0 a1 a2 a3, inv ab → IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpecSret 4 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | _⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); exact h ab sret a0 a1 a2 a3 hab
theorem irFnOkWith_abiSret5 (h : ∀ ab sret a0 a1 a2 a3 a4, inv ab → IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpecSret 5 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | _⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); exact h ab sret a0 a1 a2 a3 a4 hab
theorem irFnOkWith_abiSret6 (h : ∀ ab sret a0 a1 a2 a3 a4 a5, inv ab → IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpecSret 6 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | _⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); exact h ab sret a0 a1 a2 a3 a4 a5 hab
theorem irFnOkWith_abiSret7 (h : ∀ ab sret a0 a1 a2 a3 a4 a5 a6, inv ab → IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpecSret 7 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | _⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); obtain ⟨a6, rfl⟩ := ha v6 (by simp); exact h ab sret a0 a1 a2 a3 a4 a5 a6 hab
theorem irFnOkWith_abiSret8 (h : ∀ ab sret a0 a1 a2 a3 a4 a5 a6 a7, inv ab → IRReaches fn callees ab (fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab fn.allocas 0)
      fn.entry [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] (s.pre { x8 := sret, x0 := a0, x1 := a1, x2 := a2, x3 := a3, x4 := a4, x5 := a5, x6 := a6, x7 := a7 } ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with | [] => fun rv => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount rv ∗ allocasUninit ab [] 0 | _ => abiCallPostSret s [.i64 sret, .i64 a0, .i64 a1, .i64 a2, .i64 a3, .i64 a4, .i64 a5, .i64 a6, .i64 a7] retCount)) :
    IRFnOkWith inv fn callees (abiCallSpecSret 8 retCount s) :=
  irFnOkWith_abiSret_general fun ab sret rest hab hl ha => by
    rcases rest with _ | ⟨v0, _ | ⟨v1, _ | ⟨v2, _ | ⟨v3, _ | ⟨v4, _ | ⟨v5, _ | ⟨v6, _ | ⟨v7, _ | _⟩⟩⟩⟩⟩⟩⟩⟩ <;> try simp at hl
    obtain ⟨a0, rfl⟩ := ha v0 (by simp); obtain ⟨a1, rfl⟩ := ha v1 (by simp); obtain ⟨a2, rfl⟩ := ha v2 (by simp); obtain ⟨a3, rfl⟩ := ha v3 (by simp); obtain ⟨a4, rfl⟩ := ha v4 (by simp); obtain ⟨a5, rfl⟩ := ha v5 (by simp); obtain ⟨a6, rfl⟩ := ha v6 (by simp); obtain ⟨a7, rfl⟩ := ha v7 (by simp); exact h ab sret a0 a1 a2 a3 a4 a5 a6 a7 hab

end Mod16AndPolyIntro

/-- Exact mod-16 per-alloca `AbiBridge` soundness (`AllocaBaseBoundsMod16Ok`). -/
theorem liftFnAtom_abi_sound_alloca_bounds_mod16
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec) (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaBoundsMod16 hints.layout.allocaOffs fn callees (abiCallSpec argCount retCount abiSpec))
    (hret : retCount ≤ 2 := by decide) (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound_alloca_bounds_mod16 atom m hints fn callees (abiCallSpec argCount retCount abiSpec)
    abiSpec entryBin hctx hdec hall64 hentryBin hcallees
    (fnAbiBridge_of_only hlocs hrets hstack honly hret) hok hnonnull hcallAddr

/-- Symbolic `maxCalleeStack`-overriding exact mod-16 per-alloca `AbiBridge` soundness. -/
theorem liftFnAtom_abi_sound_withMaxCalleeStack_alloca_bounds_mod16
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec) (argCount retCount mcs : Nat) {entryBin : FnBlockInHint}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaBoundsMod16 hints.layout.allocaOffs fn callees (abiCallSpec argCount retCount abiSpec))
    (hret : retCount ≤ 2 := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true := by
      first
      | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
      | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sound_alloca_bounds_mod16 atom m
    { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx
    (checkFnDecompiled_withMaxCalleeStack mcs hdec) (allBlockIn64_withMaxCalleeStack mcs hall64)
    hentryBin hlocs hrets hstack honly hcallees hok hret hnonnull hcallAddr

/-- Exact mod-16 per-alloca `x8`-`sret` `AbiBridge` soundness (`AllocaBaseBoundsMod16Ok`). -/
theorem liftFnAtom_abi_sret_sound_alloca_bounds_mod16
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec) (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaBoundsMod16 hints.layout.allocaOffs fn callees (abiCallSpecSret argCount retCount abiSpec))
    (hret : retCount ≤ 2 := by decide) (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound_alloca_bounds_mod16 atom m hints fn callees (abiCallSpecSret argCount retCount abiSpec)
    abiSpec entryBin hctx hdec hall64 hentryBin hcallees
    (fnAbiBridge_of_only_sret hlocs hrets hstack honly hret) hok hnonnull hcallAddr

/-- Symbolic `maxCalleeStack`-overriding exact mod-16 per-alloca `x8`-`sret` `AbiBridge` soundness. -/
theorem liftFnAtom_abi_sret_sound_withMaxCalleeStack_alloca_bounds_mod16
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec) (argCount retCount mcs : Nat) {entryBin : FnBlockInHint}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOkAllocaBoundsMod16 hints.layout.allocaOffs fn callees (abiCallSpecSret argCount retCount abiSpec))
    (hret : retCount ≤ 2 := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true := by
      first
      | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
      | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sret_sound_alloca_bounds_mod16 atom m
    { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx
    (checkFnDecompiled_withMaxCalleeStack mcs hdec) (allBlockIn64_withMaxCalleeStack mcs hall64)
    hentryBin hlocs hrets hstack honly hcallees hok hret hnonnull hcallAddr

end VDec.Lift
