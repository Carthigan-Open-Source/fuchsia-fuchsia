/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.StateBridge
import ProofLib.Sep.Tactics

/-!
# Explicit-Oracle Evaluators & Soundness for `Op.undef64` (`VDec.Extract.Oracle`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Extends pure (`evalPureOpsOracle`, `evalPureFuelOracle`) and state-passing
  (`evalStateOpsOracle`, `evalStateFuelOracle`) `LowIR` evaluators with an explicit oracle
  `oracle : Nat → BitVec 64` for `Op.undef64` (e.g., dead/uninitialized payload registers such as
  `x1` on the `None` branch of a 2-register return). Soundness (`evalPureFuelOracle_sound`,
  `evalStateFuelOracle_sound`, and `liftFnAtom_*Oracle*_sound`) quantifies universally over ALL
  `oracle : Nat → BitVec 64`, ensuring callers prove oracle-independence or relational specs that
  hold for every possible undefined value.
-/

public section

set_option autoImplicit false

namespace VDec.Extract

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift

/-! ## Oracle-Indexed Pure / Read-Only Evaluator -/

/-- Oracle-indexed pure / read-only evaluator for straight-line `LowIR` operations.
    Supports non-`allocaAddr` `.pure` ops, `.load`, `.loadPair64`, `.loadD`, and `.undef64`
    (reading `oracle oidx` and advancing `oidx + 1`). -/
@[expose] def evalPureOpsOracle (symAddr : SymId → BitVec 64) (mem : List ReadRegion)
    (oracle : Nat → BitVec 64) :
    List Op → List Val → Nat → Option (List Val × Nat)
  | [], env, oidx => some (env, oidx)
  | .pure (.allocaAddr _ _) _ :: _, _, _ => none
  | .pure op args :: rest, env, oidx =>
      evalPureOpsOracle symAddr mem oracle rest
        (evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) :: env) oidx
  | .undef64 :: rest, env, oidx =>
      evalPureOpsOracle symAddr mem oracle rest (.i64 (oracle oidx) :: env) (oidx + 1)
  | .load w signed out64 addrIdx :: rest, env, oidx => do
      let bs ← readMemRegions mem (envGet env addrIdx).as64 w
      evalPureOpsOracle symAddr mem oracle rest (decodeLoadVal w signed out64 bs :: env) oidx
  | .loadPair64 addrIdx :: rest, env, oidx => do
      let bs ← readMemRegions16 mem (envGet env addrIdx).as64
      evalPureOpsOracle symAddr mem oracle rest
        (.i64 (Arm64.word64OfBytesLE (bs.drop 8) 0) ::
         .i64 (Arm64.word64OfBytesLE (bs.take 8) 0) :: env) oidx
  | .loadD addrIdx :: rest, env, oidx => do
      let bs ← readMemRegions mem (envGet env addrIdx).as64 .X64
      evalPureOpsOracle symAddr mem oracle rest
        (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env) oidx
  | _, _, _ => none

/-- Fuel-indexed oracle-passing pure / read-only evaluator for a `LowIR` CFG. -/
@[expose] def evalPureFuelOracle (fn : IRFn) (symAddr : SymId → BitVec 64)
    (mem : List ReadRegion) (oracle : Nat → BitVec 64) :
    Nat → BlockId → List Val → Nat → Option (List Val × Nat)
  | 0, _, _, _ => none
  | fuel + 1, bid, args, oidx => do
      let blk ← fn.blocks[bid]?
      let (env, oidx') ← evalPureOpsOracle symAddr mem oracle blk.ops args.reverse oidx
      match blk.term with
      | .ret vs => some (envGetList env vs, oidx')
      | .jump tgt jargs =>
          evalPureFuelOracle fn symAddr mem oracle fuel tgt (envGetList env jargs) oidx'
      | .condBr c tTgt tArgs fTgt fArgs =>
          if evalCond env c then
            evalPureFuelOracle fn symAddr mem oracle fuel tTgt (envGetList env tArgs) oidx'
          else
            evalPureFuelOracle fn symAddr mem oracle fuel fTgt (envGetList env fArgs) oidx'
      | .switch scrut cases =>
          match lookupSwitch (envGet env scrut).as64 cases with
          | some (tgt, jargs) =>
              evalPureFuelOracle fn symAddr mem oracle fuel tgt (envGetList env jargs) oidx'
          | none => none
      | _ => none

/-! ## Oracle-Indexed State-Passing Read-Write Evaluator -/

/-- Oracle-indexed state-passing evaluator for straight-line `LowIR` operations over read-only
    regions `ro` and disjoint read-write regions `rw`. Supports non-`allocaAddr` `.pure`,
    `.undef64`, `.load`, `.loadPair64`, `.loadD`, `.store`, and `.storePair64`. -/
@[expose] def evalStateOpsOracle (symAddr : SymId → BitVec 64) (ro : List ReadRegion)
    (oracle : Nat → BitVec 64) :
    List Op → List Val → List RWRegion → Nat → Option (List Val × List RWRegion × Nat)
  | [], env, rw, oidx => some (env, rw, oidx)
  | .pure (.allocaAddr _ _) _ :: _, _, _, _ => none
  | .pure op args :: rest, env, rw, oidx =>
      evalStateOpsOracle symAddr ro oracle rest
        (evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) :: env) rw oidx
  | .undef64 :: rest, env, rw, oidx =>
      evalStateOpsOracle symAddr ro oracle rest (.i64 (oracle oidx) :: env) rw (oidx + 1)
  | .load w signed out64 addrIdx :: rest, env, rw, oidx => do
      let bs ← readStateMem ro rw (envGet env addrIdx).as64 w
      evalStateOpsOracle symAddr ro oracle rest (decodeLoadVal w signed out64 bs :: env) rw oidx
  | .loadPair64 addrIdx :: rest, env, rw, oidx => do
      let bs ← readStateMem16 ro rw (envGet env addrIdx).as64
      evalStateOpsOracle symAddr ro oracle rest
        (.i64 (Arm64.word64OfBytesLE (bs.drop 8) 0) ::
         .i64 (Arm64.word64OfBytesLE (bs.take 8) 0) :: env) rw oidx
  | .loadD addrIdx :: rest, env, rw, oidx => do
      let bs ← readStateMem ro rw (envGet env addrIdx).as64 .X64
      evalStateOpsOracle symAddr ro oracle rest
        (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env) rw oidx
  | .store w addrIdx valIdx :: rest, env, rw, oidx => do
      let rw' ← writeRWRegions rw (envGet env addrIdx).as64
        (encodeStoreVal w (envGet env valIdx))
      evalStateOpsOracle symAddr ro oracle rest env rw' oidx
  | .storePair64 addrIdx val1Idx val2Idx :: rest, env, rw, oidx => do
      let rw' ← writeRWRegions rw (envGet env addrIdx).as64
        (Arm64.leBytes64 (envGet env val1Idx).as64 ++
         Arm64.leBytes64 (envGet env val2Idx).as64)
      evalStateOpsOracle symAddr ro oracle rest env rw' oidx
  | _, _, _, _ => none

/-- Fuel-indexed oracle-passing state evaluator for a `LowIR` CFG. -/
@[expose] def evalStateFuelOracle (fn : IRFn) (symAddr : SymId → BitVec 64)
    (ro : List ReadRegion) (oracle : Nat → BitVec 64) :
    Nat → BlockId → List Val → List RWRegion → Nat → Option (List Val × List RWRegion × Nat)
  | 0, _, _, _, _ => none
  | fuel + 1, bid, args, rw, oidx => do
      let blk ← fn.blocks[bid]?
      let (env, rw', oidx') ← evalStateOpsOracle symAddr ro oracle blk.ops args.reverse rw oidx
      match blk.term with
      | .ret vs => some (envGetList env vs, rw', oidx')
      | .jump tgt jargs =>
          evalStateFuelOracle fn symAddr ro oracle fuel tgt (envGetList env jargs) rw' oidx'
      | .condBr c tTgt tArgs fTgt fArgs =>
          if evalCond env c then
            evalStateFuelOracle fn symAddr ro oracle fuel tTgt (envGetList env tArgs) rw' oidx'
          else
            evalStateFuelOracle fn symAddr ro oracle fuel fTgt (envGetList env fArgs) rw' oidx'
      | .switch scrut cases =>
          match lookupSwitch (envGet env scrut).as64 cases with
          | some (tgt, jargs) =>
              evalStateFuelOracle fn symAddr ro oracle fuel tgt (envGetList env jargs) rw' oidx'
          | none => none
      | _ => none

/-! ## Private Oracle Congruence & Helper Lemmas -/

private def oracleUpdate (oracle : Nat → BitVec 64) (idx : Nat) (v : BitVec 64) :
    Nat → BitVec 64 :=
  fun i => if i = idx then v else oracle i

private def oracleSplice (oracle0 oracle1 : Nat → BitVec 64) (cut : Nat) :
    Nat → BitVec 64 :=
  fun i => if i < cut then oracle0 i else oracle1 i

private theorem encodeStoreVal_len' (w : MemWidth) (v : Val) :
    (encodeStoreVal w v).length = w.bytes := by
  cases w <;> rfl

private theorem evalPureOpsOracle_oidx_le {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {oracle : Nat → BitVec 64} {ops : List Op} {env env' : List Val} {oidx oidx' : Nat}
    (h : evalPureOpsOracle symAddr mem oracle ops env oidx = some (env', oidx')) :
    oidx ≤ oidx' := by
  induction ops generalizing env oidx with
  | nil =>
      simp only [evalPureOpsOracle, Option.some.injEq, Prod.mk.injEq] at h
      omega
  | cons op rest ih =>
      cases op with
      | pure p args =>
          cases p with
          | allocaAddr _ _ => simp [evalPureOpsOracle] at h
          | _ => exact ih h
      | undef64 =>
          have h' := ih h
          omega
      | load w signed out64 addrIdx =>
          simp only [evalPureOpsOracle, bind, Option.bind] at h
          cases hr : readMemRegions mem (envGet env addrIdx).as64 w with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h; exact ih h
      | loadPair64 addrIdx =>
          simp only [evalPureOpsOracle, bind, Option.bind] at h
          cases hr : readMemRegions16 mem (envGet env addrIdx).as64 with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h; exact ih h
      | loadD addrIdx =>
          simp only [evalPureOpsOracle, bind, Option.bind] at h
          cases hr : readMemRegions mem (envGet env addrIdx).as64 .X64 with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h; exact ih h
      | loadQ _ | loadPairQ _ | loadVecN _ _ _ | store _ _ _ | storePair64 _ _ _ | storeD _ _ | storeQ _ _ | storePairQ _ _ _ | storeVecN _ _ _
      | loadAtomic _ _ _ | storeAtomic _ _ _ | atomicRmw _ _ _ _ _ | cas _ _ _ _ _ | stxr _ _ _
      | call _ _ _ | callIndirect _ _ _ =>
          simp [evalPureOpsOracle] at h

private theorem evalPureOpsOracle_congr_ge {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {oracle1 oracle2 : Nat → BitVec 64} {ops : List Op} {env : List Val} {oidx : Nat}
    (hcongr : ∀ i, oidx ≤ i → oracle1 i = oracle2 i) :
    evalPureOpsOracle symAddr mem oracle1 ops env oidx =
      evalPureOpsOracle symAddr mem oracle2 ops env oidx := by
  induction ops generalizing env oidx with
  | nil => rfl
  | cons op rest ih =>
      cases op with
      | pure p args =>
          cases p with
          | allocaAddr _ _ => rfl
          | _ => exact ih hcongr
      | undef64 =>
          simp only [evalPureOpsOracle]
          rw [hcongr oidx (Nat.le_refl _)]
          exact ih fun i hi => hcongr i (by omega)
      | load w signed out64 addrIdx =>
          simp only [evalPureOpsOracle, bind, Option.bind]
          cases readMemRegions mem (envGet env addrIdx).as64 w with
          | none => rfl
          | some bs => exact ih hcongr
      | loadPair64 addrIdx =>
          simp only [evalPureOpsOracle, bind, Option.bind]
          cases readMemRegions16 mem (envGet env addrIdx).as64 with
          | none => rfl
          | some bs => exact ih hcongr
      | loadD addrIdx =>
          simp only [evalPureOpsOracle, bind, Option.bind]
          cases readMemRegions mem (envGet env addrIdx).as64 .X64 with
          | none => rfl
          | some bs => exact ih hcongr
      | loadQ _ | loadPairQ _ | loadVecN _ _ _ | store _ _ _ | storePair64 _ _ _ | storeD _ _ | storeQ _ _ | storePairQ _ _ _ | storeVecN _ _ _
      | loadAtomic _ _ _ | storeAtomic _ _ _ | atomicRmw _ _ _ _ _ | cas _ _ _ _ _ | stxr _ _ _
      | call _ _ _ | callIndirect _ _ _ =>
          rfl

private theorem evalPureOpsOracle_congr_lt {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {oracle1 oracle2 : Nat → BitVec 64} {ops : List Op} {env env' : List Val} {oidx oidx' : Nat}
    (h : evalPureOpsOracle symAddr mem oracle1 ops env oidx = some (env', oidx'))
    (hcongr : ∀ i, i < oidx' → oracle2 i = oracle1 i) :
    evalPureOpsOracle symAddr mem oracle2 ops env oidx = some (env', oidx') := by
  induction ops generalizing env oidx with
  | nil => exact h
  | cons op rest ih =>
      cases op with
      | pure p args =>
          cases p with
          | allocaAddr _ _ => simp [evalPureOpsOracle] at h
          | _ => exact ih h
      | undef64 =>
          have hle : oidx + 1 ≤ oidx' := evalPureOpsOracle_oidx_le h
          simp only [evalPureOpsOracle]
          rw [hcongr oidx (by omega)]
          exact ih h
      | load w signed out64 addrIdx =>
          simp only [evalPureOpsOracle, bind, Option.bind] at h ⊢
          cases hr : readMemRegions mem (envGet env addrIdx).as64 w with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h ⊢; exact ih h
      | loadPair64 addrIdx =>
          simp only [evalPureOpsOracle, bind, Option.bind] at h ⊢
          cases hr : readMemRegions16 mem (envGet env addrIdx).as64 with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h ⊢; exact ih h
      | loadD addrIdx =>
          simp only [evalPureOpsOracle, bind, Option.bind] at h ⊢
          cases hr : readMemRegions mem (envGet env addrIdx).as64 .X64 with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h ⊢; exact ih h
      | loadQ _ | loadPairQ _ | loadVecN _ _ _ | store _ _ _ | storePair64 _ _ _ | storeD _ _ | storeQ _ _ | storePairQ _ _ _ | storeVecN _ _ _
      | loadAtomic _ _ _ | storeAtomic _ _ _ | atomicRmw _ _ _ _ _ | cas _ _ _ _ _ | stxr _ _ _
      | call _ _ _ | callIndirect _ _ _ =>
          simp [evalPureOpsOracle] at h

private theorem evalPureFuelOracle_congr_ge {fn : IRFn} {symAddr : SymId → BitVec 64}
    {mem : List ReadRegion} {oracle1 oracle2 : Nat → BitVec 64} {fuel : Nat}
    {bid : BlockId} {args : List Val} {oidx : Nat}
    (hcongr : ∀ i, oidx ≤ i → oracle1 i = oracle2 i) :
    evalPureFuelOracle fn symAddr mem oracle1 fuel bid args oidx =
      evalPureFuelOracle fn symAddr mem oracle2 fuel bid args oidx := by
  induction fuel generalizing bid args oidx with
  | zero => rfl
  | succ f ih =>
      simp only [evalPureFuelOracle, bind, Option.bind]
      cases fn.blocks[bid]? with
      | none => rfl
      | some blk =>
          dsimp only
          rw [evalPureOpsOracle_congr_ge hcongr]
          cases hops : evalPureOpsOracle symAddr mem oracle2 blk.ops args.reverse oidx with
          | none => rfl
          | some st =>
              rcases st with ⟨env, oidx'⟩
              have hle : oidx ≤ oidx' := evalPureOpsOracle_oidx_le hops
              have hcongr' : ∀ i, oidx' ≤ i → oracle1 i = oracle2 i := fun i hi =>
                hcongr i (Nat.le_trans hle hi)
              dsimp only
              cases hterm : blk.term with
              | ret _ => rfl
              | jump tgt jargs => exact ih hcongr'
              | condBr c tTgt tArgs fTgt fArgs =>
                  dsimp only
                  by_cases hc : evalCond env c = true
                  · simp only [hc, ↓reduceIte]; exact ih hcongr'
                  · simp only [hc]; exact ih hcongr'
              | switch scrut cases =>
                  dsimp only
                  cases lookupSwitch (envGet env scrut).as64 cases with
                  | none => rfl
                  | some arm => exact ih hcongr'
              | tailCall _ _ | callNoRet _ _ | tailCallIndirect _ _ | unreachable => rfl

private theorem evalStateOpsOracle_oidx_le {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {oracle : Nat → BitVec 64} {ops : List Op} {env env' : List Val}
    {rw rw' : List RWRegion} {oidx oidx' : Nat}
    (h : evalStateOpsOracle symAddr ro oracle ops env rw oidx = some (env', rw', oidx')) :
    oidx ≤ oidx' := by
  induction ops generalizing env rw oidx with
  | nil =>
      simp only [evalStateOpsOracle, Option.some.injEq, Prod.mk.injEq] at h
      omega
  | cons op rest ih =>
      cases op with
      | pure p args =>
          cases p with
          | allocaAddr _ _ => simp [evalStateOpsOracle] at h
          | _ => exact ih h
      | undef64 =>
          have h' := ih h
          omega
      | load w signed out64 addrIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind] at h
          cases hr : readStateMem ro rw (envGet env addrIdx).as64 w with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h; exact ih h
      | loadPair64 addrIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind] at h
          cases hr : readStateMem16 ro rw (envGet env addrIdx).as64 with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h; exact ih h
      | loadD addrIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind] at h
          cases hr : readStateMem ro rw (envGet env addrIdx).as64 .X64 with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h; exact ih h
      | store w addrIdx valIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind] at h
          cases hw : writeRWRegions rw (envGet env addrIdx).as64 (encodeStoreVal w (envGet env valIdx)) with
          | none => simp [hw] at h
          | some rw1 => simp only [hw] at h; exact ih h
      | storePair64 addrIdx val1Idx val2Idx =>
          simp only [evalStateOpsOracle, bind, Option.bind] at h
          cases hw : writeRWRegions rw (envGet env addrIdx).as64
              (Arm64.leBytes64 (envGet env val1Idx).as64 ++ Arm64.leBytes64 (envGet env val2Idx).as64) with
          | none => simp [hw] at h
          | some rw1 => simp only [hw] at h; exact ih h
      | loadQ _ | loadPairQ _ | loadVecN _ _ _ | storeD _ _ | storeQ _ _ | storePairQ _ _ _ | storeVecN _ _ _
      | loadAtomic _ _ _ | storeAtomic _ _ _ | atomicRmw _ _ _ _ _ | cas _ _ _ _ _ | stxr _ _ _
      | call _ _ _ | callIndirect _ _ _ =>
          simp [evalStateOpsOracle] at h

private theorem evalStateOpsOracle_congr_ge {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {oracle1 oracle2 : Nat → BitVec 64} {ops : List Op} {env : List Val}
    {rw : List RWRegion} {oidx : Nat}
    (hcongr : ∀ i, oidx ≤ i → oracle1 i = oracle2 i) :
    evalStateOpsOracle symAddr ro oracle1 ops env rw oidx =
      evalStateOpsOracle symAddr ro oracle2 ops env rw oidx := by
  induction ops generalizing env rw oidx with
  | nil => rfl
  | cons op rest ih =>
      cases op with
      | pure p args =>
          cases p with
          | allocaAddr _ _ => rfl
          | _ => exact ih hcongr
      | undef64 =>
          simp only [evalStateOpsOracle]
          rw [hcongr oidx (Nat.le_refl _)]
          exact ih fun i hi => hcongr i (by omega)
      | load w signed out64 addrIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind]
          cases readStateMem ro rw (envGet env addrIdx).as64 w with
          | none => rfl
          | some bs => exact ih hcongr
      | loadPair64 addrIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind]
          cases readStateMem16 ro rw (envGet env addrIdx).as64 with
          | none => rfl
          | some bs => exact ih hcongr
      | loadD addrIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind]
          cases readStateMem ro rw (envGet env addrIdx).as64 .X64 with
          | none => rfl
          | some bs => exact ih hcongr
      | store w addrIdx valIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind]
          cases writeRWRegions rw (envGet env addrIdx).as64 (encodeStoreVal w (envGet env valIdx)) with
          | none => rfl
          | some rw1 => exact ih hcongr
      | storePair64 addrIdx val1Idx val2Idx =>
          simp only [evalStateOpsOracle, bind, Option.bind]
          cases writeRWRegions rw (envGet env addrIdx).as64
              (Arm64.leBytes64 (envGet env val1Idx).as64 ++ Arm64.leBytes64 (envGet env val2Idx).as64) with
          | none => rfl
          | some rw1 => exact ih hcongr
      | loadQ _ | loadPairQ _ | loadVecN _ _ _ | storeD _ _ | storeQ _ _ | storePairQ _ _ _ | storeVecN _ _ _
      | loadAtomic _ _ _ | storeAtomic _ _ _ | atomicRmw _ _ _ _ _ | cas _ _ _ _ _ | stxr _ _ _
      | call _ _ _ | callIndirect _ _ _ =>
          rfl

private theorem evalStateOpsOracle_congr_lt {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {oracle1 oracle2 : Nat → BitVec 64} {ops : List Op} {env env' : List Val}
    {rw rw' : List RWRegion} {oidx oidx' : Nat}
    (h : evalStateOpsOracle symAddr ro oracle1 ops env rw oidx = some (env', rw', oidx'))
    (hcongr : ∀ i, i < oidx' → oracle2 i = oracle1 i) :
    evalStateOpsOracle symAddr ro oracle2 ops env rw oidx = some (env', rw', oidx') := by
  induction ops generalizing env rw oidx with
  | nil => exact h
  | cons op rest ih =>
      cases op with
      | pure p args =>
          cases p with
          | allocaAddr _ _ => simp [evalStateOpsOracle] at h
          | _ => exact ih h
      | undef64 =>
          have hle : oidx + 1 ≤ oidx' := evalStateOpsOracle_oidx_le h
          simp only [evalStateOpsOracle]
          rw [hcongr oidx (by omega)]
          exact ih h
      | load w signed out64 addrIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind] at h ⊢
          cases hr : readStateMem ro rw (envGet env addrIdx).as64 w with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h ⊢; exact ih h
      | loadPair64 addrIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind] at h ⊢
          cases hr : readStateMem16 ro rw (envGet env addrIdx).as64 with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h ⊢; exact ih h
      | loadD addrIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind] at h ⊢
          cases hr : readStateMem ro rw (envGet env addrIdx).as64 .X64 with
          | none => simp [hr] at h
          | some bs => simp only [hr] at h ⊢; exact ih h
      | store w addrIdx valIdx =>
          simp only [evalStateOpsOracle, bind, Option.bind] at h ⊢
          cases hw : writeRWRegions rw (envGet env addrIdx).as64 (encodeStoreVal w (envGet env valIdx)) with
          | none => simp [hw] at h
          | some rw1 => simp only [hw] at h ⊢; exact ih h
      | storePair64 addrIdx val1Idx val2Idx =>
          simp only [evalStateOpsOracle, bind, Option.bind] at h ⊢
          cases hw : writeRWRegions rw (envGet env addrIdx).as64
              (Arm64.leBytes64 (envGet env val1Idx).as64 ++ Arm64.leBytes64 (envGet env val2Idx).as64) with
          | none => simp [hw] at h
          | some rw1 => simp only [hw] at h ⊢; exact ih h
      | loadQ _ | loadPairQ _ | loadVecN _ _ _ | storeD _ _ | storeQ _ _ | storePairQ _ _ _ | storeVecN _ _ _
      | loadAtomic _ _ _ | storeAtomic _ _ _ | atomicRmw _ _ _ _ _ | cas _ _ _ _ _ | stxr _ _ _
      | call _ _ _ | callIndirect _ _ _ =>
          simp [evalStateOpsOracle] at h

private theorem evalStateFuelOracle_congr_ge {fn : IRFn} {symAddr : SymId → BitVec 64}
    {ro : List ReadRegion} {oracle1 oracle2 : Nat → BitVec 64} {fuel : Nat}
    {bid : BlockId} {args : List Val} {rw : List RWRegion} {oidx : Nat}
    (hcongr : ∀ i, oidx ≤ i → oracle1 i = oracle2 i) :
    evalStateFuelOracle fn symAddr ro oracle1 fuel bid args rw oidx =
      evalStateFuelOracle fn symAddr ro oracle2 fuel bid args rw oidx := by
  induction fuel generalizing bid args rw oidx with
  | zero => rfl
  | succ f ih =>
      simp only [evalStateFuelOracle, bind, Option.bind]
      cases fn.blocks[bid]? with
      | none => rfl
      | some blk =>
          dsimp only
          rw [evalStateOpsOracle_congr_ge hcongr]
          cases hops : evalStateOpsOracle symAddr ro oracle2 blk.ops args.reverse rw oidx with
          | none => rfl
          | some st =>
              rcases st with ⟨env, rw1, oidx'⟩
              have hle : oidx ≤ oidx' := evalStateOpsOracle_oidx_le hops
              have hcongr' : ∀ i, oidx' ≤ i → oracle1 i = oracle2 i := fun i hi =>
                hcongr i (Nat.le_trans hle hi)
              dsimp only
              cases hterm : blk.term with
              | ret _ => rfl
              | jump tgt jargs => exact ih hcongr'
              | condBr c tTgt tArgs fTgt fArgs =>
                  dsimp only
                  by_cases hc : evalCond env c = true
                  · simp only [hc, ↓reduceIte]; exact ih hcongr'
                  · simp only [hc]; exact ih hcongr'
              | switch scrut cases =>
                  dsimp only
                  cases lookupSwitch (envGet env scrut).as64 cases with
                  | none => rfl
                  | some arm => exact ih hcongr'
              | tailCall _ _ | callNoRet _ _ | tailCallIndirect _ _ | unreachable => rfl

/-! ## Soundness of Oracle-Indexed Evaluators -/

/-- Soundness of straight-line oracle-indexed pure / read-only evaluation into `wpOps`
    (quantified universally over all `oracle : Nat → BitVec 64`). -/
theorem evalPureOpsOracle_sound {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {regs : List SepRegion} {ops : List Op} {env : List Val} {oidx : Nat}
    {R : SepProp} {k : List Val → SepProp → Prop}
    (hstep : ∀ oracle : Nat → BitVec 64,
      ∃ env' oidx',
        evalPureOpsOracle callees.symAddr (sepRegionsToMem regs) oracle ops env oidx =
          some (env', oidx'))
    (hk : ∀ oracle env' oidx',
      evalPureOpsOracle callees.symAddr (sepRegionsToMem regs) oracle ops env oidx =
        some (env', oidx') →
      wpOps callees ab [] env' (regionsOwn regs ∗ R) k) :
    wpOps callees ab ops env (regionsOwn regs ∗ R) k := by
  induction ops generalizing env oidx with
  | nil =>
      exact hk (fun _ => 0#64) env oidx rfl
  | cons op rest ih =>
      cases op with
      | pure p args =>
          cases p with
          | allocaAddr _ _ =>
              rcases hstep (fun _ => 0#64) with ⟨_, _, h⟩
              simp [evalPureOpsOracle] at h
          | _ =>
              apply wpOps_step
              dsimp only [wpOpStep]
              rw [evalPureOp_allocaBase_irrel callees.symAddr ab (fun _ => 0#64) _ _
                (by intro _ _ h; cases h)]
              exact ih hstep hk
      | undef64 =>
          apply wpOps_step
          intro v
          refine ih (oidx := oidx + 1) ?_ ?_
          · intro oracle
            let o' := oracleUpdate oracle oidx v
            rcases hstep o' with ⟨env', oidx', hev⟩
            simp only [evalPureOpsOracle, o', oracleUpdate, ↓reduceIte] at hev
            rw [evalPureOpsOracle_congr_ge (oracle2 := oracle)
              (fun i hi => by simp [oracleUpdate, show i ≠ oidx by omega])] at hev
            exact ⟨env', oidx', hev⟩
          · intro oracle env' oidx' hev
            let o' := oracleUpdate oracle oidx v
            have hev' :
                evalPureOpsOracle callees.symAddr (sepRegionsToMem regs) o'
                  (.undef64 :: rest) env oidx = some (env', oidx') := by
              simp only [evalPureOpsOracle, o', oracleUpdate, ↓reduceIte]
              rw [evalPureOpsOracle_congr_ge (oracle2 := oracle)
                (fun i hi => by simp [oracleUpdate, show i ≠ oidx by omega])]
              exact hev
            exact hk o' env' oidx' hev'
      | load w signed out64 addrIdx =>
          cases hread : readMemRegions (sepRegionsToMem regs) (envGet env addrIdx).as64 w with
          | none =>
              rcases hstep (fun _ => 0#64) with ⟨_, _, h⟩
              simp [evalPureOpsOracle, hread] at h
          | some bs =>
              rcases readMemRegions_sound hread with ⟨dq, Rreg, hlen, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs, Rreg ∗ R, hlen, ?_, ?_⟩
              · exact Entails.trans (sepConj_mono_left R hfwd) (by sep_perm)
              · refine wpOps.conseq ?_ (ih (oidx := oidx) ?_ ?_)
                · exact Entails.trans (by sep_perm) (sepConj_mono_left R hbwd)
                · intro oracle
                  rcases hstep oracle with ⟨env', oidx', h⟩
                  simp only [evalPureOpsOracle, bind, Option.bind, hread] at h
                  exact ⟨env', oidx', h⟩
                · intro oracle env' oidx' h
                  apply hk oracle env' oidx'
                  simp only [evalPureOpsOracle, bind, Option.bind, hread]
                  exact h
      | loadPair64 addrIdx =>
          cases hread : readMemRegions16 (sepRegionsToMem regs) (envGet env addrIdx).as64 with
          | none =>
              rcases hstep (fun _ => 0#64) with ⟨_, _, h⟩
              simp [evalPureOpsOracle, hread] at h
          | some bs =>
              rcases readMemRegions16_sound hread with ⟨dq, Rreg, hlen1, hlen2, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs.take 8, bs.drop 8, Rreg ∗ R, hlen1, hlen2, ?_, ?_⟩
              · exact Entails.trans (sepConj_mono_left R hfwd) (by sep_perm)
              · refine wpOps.conseq ?_ (ih (oidx := oidx) ?_ ?_)
                · exact Entails.trans (by sep_perm) (sepConj_mono_left R hbwd)
                · intro oracle
                  rcases hstep oracle with ⟨env', oidx', h⟩
                  simp only [evalPureOpsOracle, bind, Option.bind, hread] at h
                  exact ⟨env', oidx', h⟩
                · intro oracle env' oidx' h
                  apply hk oracle env' oidx'
                  simp only [evalPureOpsOracle, bind, Option.bind, hread]
                  exact h
      | loadD addrIdx =>
          cases hread : readMemRegions (sepRegionsToMem regs) (envGet env addrIdx).as64 .X64 with
          | none =>
              rcases hstep (fun _ => 0#64) with ⟨_, _, h⟩
              simp [evalPureOpsOracle, hread] at h
          | some bs =>
              rcases readMemRegions_sound hread with ⟨dq, Rreg, hlen, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs, Rreg ∗ R, hlen, ?_, ?_⟩
              · exact Entails.trans (sepConj_mono_left R hfwd) (by sep_perm)
              · refine wpOps.conseq ?_ (ih (oidx := oidx) ?_ ?_)
                · exact Entails.trans (by sep_perm) (sepConj_mono_left R hbwd)
                · intro oracle
                  rcases hstep oracle with ⟨env', oidx', h⟩
                  simp only [evalPureOpsOracle, bind, Option.bind, hread] at h
                  exact ⟨env', oidx', h⟩
                · intro oracle env' oidx' h
                  apply hk oracle env' oidx'
                  simp only [evalPureOpsOracle, bind, Option.bind, hread]
                  exact h
      | loadQ _ | loadPairQ _ | loadVecN _ _ _ | store _ _ _ | storePair64 _ _ _ | storeD _ _ | storeQ _ _ | storePairQ _ _ _ | storeVecN _ _ _
      | loadAtomic _ _ _ | storeAtomic _ _ _ | atomicRmw _ _ _ _ _ | cas _ _ _ _ _ | stxr _ _ _
      | call _ _ _ | callIndirect _ _ _ =>
          rcases hstep (fun _ => 0#64) with ⟨_, _, h⟩
          simp [evalPureOpsOracle] at h

/-- Once-and-for-all soundness of `evalPureFuelOracle` into `IRReaches` (quantified over all
    `oracle : Nat → BitVec 64`). -/
theorem evalPureFuelOracle_sound {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {regs : List SepRegion} {post : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args : List Val} {oidx : Nat} {R : SepProp}
    (heval : ∀ oracle : Nat → BitVec 64,
      ∃ retVals oidx',
        evalPureFuelOracle fn callees.symAddr (sepRegionsToMem regs) oracle fuel bid args oidx =
          some (retVals, oidx') ∧
        (regionsOwn regs ∗ R ⊢ post retVals)) :
    IRReaches fn callees ab post bid args (regionsOwn regs ∗ R) := by
  induction fuel generalizing bid args oidx with
  | zero =>
      rcases heval (fun _ => 0#64) with ⟨_, _, h, _⟩
      simp [evalPureFuelOracle] at h
  | succ fuel ih =>
      cases hblk : fn.blocks[bid]? with
      | none =>
          rcases heval (fun _ => 0#64) with ⟨_, _, h, _⟩
          simp [evalPureFuelOracle, hblk] at h
      | some blk =>
          apply IRReaches.step hblk
          dsimp only [wpBlock]
          refine evalPureOpsOracle_sound (oidx := oidx) ?_ ?_
          · intro oracle
            rcases heval oracle with ⟨retVals, oidx', h, _⟩
            simp only [evalPureFuelOracle, bind, Option.bind, hblk] at h
            cases hops : evalPureOpsOracle callees.symAddr (sepRegionsToMem regs) oracle
                blk.ops args.reverse oidx with
            | none => simp [hops] at h
            | some st => exact ⟨st.1, st.2, rfl⟩
          · intro oracle0 env oidx1 hops
            apply wpOps.nil
            cases hterm : blk.term with
            | ret vs =>
                rcases heval oracle0 with ⟨retVals, oidx', h, hpost⟩
                simp only [evalPureFuelOracle, bind, Option.bind, hblk, hops, hterm,
                  Option.some.injEq, Prod.mk.injEq] at h
                dsimp only [wpTerm]
                rw [h.1]
                exact hpost
            | jump tgt jargs =>
                dsimp only [wpTerm]
                refine ih (oidx := oidx1) fun oracle1 => ?_
                let os := oracleSplice oracle0 oracle1 oidx1
                rcases heval os with ⟨retVals, oidx', h, hpost⟩
                have hops' : evalPureOpsOracle callees.symAddr (sepRegionsToMem regs) os
                    blk.ops args.reverse oidx = some (env, oidx1) :=
                  evalPureOpsOracle_congr_lt hops fun i hi => by
                    simp [os, oracleSplice, hi]
                simp only [evalPureFuelOracle, bind, Option.bind, hblk, hops', hterm] at h
                rw [evalPureFuelOracle_congr_ge (oracle2 := oracle1)
                  (fun i hi => by simp [os, oracleSplice, show ¬ (i < oidx1) by omega])] at h
                exact ⟨retVals, oidx', h, hpost⟩
            | condBr c tTgt tArgs fTgt fArgs =>
                dsimp only [wpTerm]
                constructor
                · intro ht
                  refine ih (oidx := oidx1) fun oracle1 => ?_
                  let os := oracleSplice oracle0 oracle1 oidx1
                  rcases heval os with ⟨retVals, oidx', h, hpost⟩
                  have hops' : evalPureOpsOracle callees.symAddr (sepRegionsToMem regs) os
                      blk.ops args.reverse oidx = some (env, oidx1) :=
                    evalPureOpsOracle_congr_lt hops fun i hi => by
                      simp [os, oracleSplice, hi]
                  simp only [evalPureFuelOracle, bind, Option.bind, hblk, hops', hterm,
                    ht, ↓reduceIte] at h
                  rw [evalPureFuelOracle_congr_ge (oracle2 := oracle1)
                    (fun i hi => by simp [os, oracleSplice, show ¬ (i < oidx1) by omega])] at h
                  exact ⟨retVals, oidx', h, hpost⟩
                · intro hf
                  refine ih (oidx := oidx1) fun oracle1 => ?_
                  let os := oracleSplice oracle0 oracle1 oidx1
                  rcases heval os with ⟨retVals, oidx', h, hpost⟩
                  have hops' : evalPureOpsOracle callees.symAddr (sepRegionsToMem regs) os
                      blk.ops args.reverse oidx = some (env, oidx1) :=
                    evalPureOpsOracle_congr_lt hops fun i hi => by
                      simp [os, oracleSplice, hi]
                  simp only [evalPureFuelOracle, bind, Option.bind, hblk, hops', hterm,
                    hf, Bool.false_eq_true, ↓reduceIte] at h
                  rw [evalPureFuelOracle_congr_ge (oracle2 := oracle1)
                    (fun i hi => by simp [os, oracleSplice, show ¬ (i < oidx1) by omega])] at h
                  exact ⟨retVals, oidx', h, hpost⟩
            | switch scrut cases =>
                cases hsw : lookupSwitch (envGet env scrut).as64 cases with
                | none =>
                    rcases heval oracle0 with ⟨_, _, h, _⟩
                    simp [evalPureFuelOracle, hblk, hops, hterm, hsw] at h
                | some arm =>
                    rcases arm with ⟨tgt, jargs⟩
                    dsimp only [wpTerm]
                    refine wpSwitch_of_lookupSwitch hsw (ih (oidx := oidx1) fun oracle1 => ?_)
                    let os := oracleSplice oracle0 oracle1 oidx1
                    rcases heval os with ⟨retVals, oidx', h, hpost⟩
                    have hops' : evalPureOpsOracle callees.symAddr (sepRegionsToMem regs) os
                        blk.ops args.reverse oidx = some (env, oidx1) :=
                      evalPureOpsOracle_congr_lt hops fun i hi => by
                        simp [os, oracleSplice, hi]
                    simp only [evalPureFuelOracle, bind, Option.bind, hblk, hops', hterm, hsw] at h
                    rw [evalPureFuelOracle_congr_ge (oracle2 := oracle1)
                      (fun i hi => by simp [os, oracleSplice, show ¬ (i < oidx1) by omega])] at h
                    exact ⟨retVals, oidx', h, hpost⟩
            | tailCall _ _ | callNoRet _ _ | tailCallIndirect _ _ | unreachable =>
                rcases heval oracle0 with ⟨_, _, h, _⟩
                simp [evalPureFuelOracle, hblk, hops, hterm] at h

/-- Soundness of straight-line oracle-indexed state-passing evaluation into `wpOps`
    (quantified universally over all `oracle : Nat → BitVec 64`). -/
theorem evalStateOpsOracle_sound {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {ops : List Op} {env : List Val}
    {rw : List RWRegion} {oidx : Nat} {R : SepProp} {k : List Val → SepProp → Prop}
    (hstep : ∀ oracle : Nat → BitVec 64,
      ∃ env' rw' oidx',
        evalStateOpsOracle callees.symAddr (sepRegionsToMem ro) oracle ops env rw oidx =
          some (env', rw', oidx'))
    (hk : ∀ oracle env' rw' oidx',
      evalStateOpsOracle callees.symAddr (sepRegionsToMem ro) oracle ops env rw oidx =
        some (env', rw', oidx') →
      wpOps callees ab [] env' (rwRegionsOwn rw' ∗ regionsOwn ro ∗ R) k) :
    wpOps callees ab ops env (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) k := by
  induction ops generalizing env rw oidx with
  | nil =>
      exact hk (fun _ => 0#64) env rw oidx rfl
  | cons op rest ih =>
      cases op with
      | pure p args =>
          cases p with
          | allocaAddr _ _ =>
              rcases hstep (fun _ => 0#64) with ⟨_, _, _, h⟩
              simp [evalStateOpsOracle] at h
          | _ =>
              apply wpOps_step
              dsimp only [wpOpStep]
              rw [evalPureOp_allocaBase_irrel callees.symAddr ab (fun _ => 0#64) _ _
                (by intro _ _ h; cases h)]
              exact ih hstep hk
      | undef64 =>
          apply wpOps_step
          intro v
          refine ih (oidx := oidx + 1) ?_ ?_
          · intro oracle
            let o' := oracleUpdate oracle oidx v
            rcases hstep o' with ⟨env', rw', oidx', hev⟩
            simp only [evalStateOpsOracle, o', oracleUpdate, ↓reduceIte] at hev
            rw [evalStateOpsOracle_congr_ge (oracle2 := oracle)
              (fun i hi => by simp [oracleUpdate, show i ≠ oidx by omega])] at hev
            exact ⟨env', rw', oidx', hev⟩
          · intro oracle env' rw' oidx' hev
            let o' := oracleUpdate oracle oidx v
            have hev' :
                evalStateOpsOracle callees.symAddr (sepRegionsToMem ro) o'
                  (.undef64 :: rest) env rw oidx = some (env', rw', oidx') := by
              simp only [evalStateOpsOracle, o', oracleUpdate, ↓reduceIte]
              rw [evalStateOpsOracle_congr_ge (oracle2 := oracle)
                (fun i hi => by simp [oracleUpdate, show i ≠ oidx by omega])]
              exact hev
            exact hk o' env' rw' oidx' hev'
      | load w signed out64 addrIdx =>
          cases hread : readStateMem (sepRegionsToMem ro) rw (envGet env addrIdx).as64 w with
          | none =>
              rcases hstep (fun _ => 0#64) with ⟨_, _, _, h⟩
              simp [evalStateOpsOracle, hread] at h
          | some bs =>
              rcases readStateMem_sound hread with ⟨dq, Rmem, hlen, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs, Rmem ∗ R, hlen, ?_, ?_⟩
              · exact Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left R hfwd) (by sep_perm))
              · refine wpOps.conseq ?_ (ih (rw := rw) (oidx := oidx) ?_ ?_)
                · exact Entails.trans (by sep_perm)
                    (Entails.trans (sepConj_mono_left R hbwd) (by sep_perm))
                · intro oracle
                  rcases hstep oracle with ⟨env', rw', oidx', h⟩
                  simp only [evalStateOpsOracle, bind, Option.bind, hread] at h
                  exact ⟨env', rw', oidx', h⟩
                · intro oracle env' rw' oidx' h
                  apply hk oracle env' rw' oidx'
                  simp only [evalStateOpsOracle, bind, Option.bind, hread]
                  exact h
      | loadPair64 addrIdx =>
          cases hread : readStateMem16 (sepRegionsToMem ro) rw (envGet env addrIdx).as64 with
          | none =>
              rcases hstep (fun _ => 0#64) with ⟨_, _, _, h⟩
              simp [evalStateOpsOracle, hread] at h
          | some bs =>
              rcases readStateMem16_sound hread with ⟨dq, Rmem, hlen1, hlen2, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs.take 8, bs.drop 8, Rmem ∗ R, hlen1, hlen2, ?_, ?_⟩
              · exact Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left R hfwd) (by sep_perm))
              · refine wpOps.conseq ?_ (ih (rw := rw) (oidx := oidx) ?_ ?_)
                · exact Entails.trans (by sep_perm)
                    (Entails.trans (sepConj_mono_left R hbwd) (by sep_perm))
                · intro oracle
                  rcases hstep oracle with ⟨env', rw', oidx', h⟩
                  simp only [evalStateOpsOracle, bind, Option.bind, hread] at h
                  exact ⟨env', rw', oidx', h⟩
                · intro oracle env' rw' oidx' h
                  apply hk oracle env' rw' oidx'
                  simp only [evalStateOpsOracle, bind, Option.bind, hread]
                  exact h
      | loadD addrIdx =>
          cases hread : readStateMem (sepRegionsToMem ro) rw (envGet env addrIdx).as64 .X64 with
          | none =>
              rcases hstep (fun _ => 0#64) with ⟨_, _, _, h⟩
              simp [evalStateOpsOracle, hread] at h
          | some bs =>
              rcases readStateMem_sound hread with ⟨dq, Rmem, hlen, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs, Rmem ∗ R, hlen, ?_, ?_⟩
              · exact Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left R hfwd) (by sep_perm))
              · refine wpOps.conseq ?_ (ih (rw := rw) (oidx := oidx) ?_ ?_)
                · exact Entails.trans (by sep_perm)
                    (Entails.trans (sepConj_mono_left R hbwd) (by sep_perm))
                · intro oracle
                  rcases hstep oracle with ⟨env', rw', oidx', h⟩
                  simp only [evalStateOpsOracle, bind, Option.bind, hread] at h
                  exact ⟨env', rw', oidx', h⟩
                · intro oracle env' rw' oidx' h
                  apply hk oracle env' rw' oidx'
                  simp only [evalStateOpsOracle, bind, Option.bind, hread]
                  exact h
      | store w addrIdx valIdx =>
          cases hwrite :
              writeRWRegions rw (envGet env addrIdx).as64 (encodeStoreVal w (envGet env valIdx)) with
          | none =>
              rcases hstep (fun _ => 0#64) with ⟨_, _, _, h⟩
              simp [evalStateOpsOracle, hwrite] at h
          | some rw1 =>
              rcases writeRWRegions_sound hwrite with ⟨Rrw, hfwd, hbwd⟩
              have hlen : (encodeStoreVal w (envGet env valIdx)).length = w.bytes :=
                encodeStoreVal_len' w (envGet env valIdx)
              rw [hlen] at hfwd
              refine wpOps_bupd (Q := ptsToUninit (envGet env addrIdx).as64 w.bytes ∗
                  (Rrw ∗ regionsOwn ro ∗ R)) ?_ ?_
              · refine Entails.trans (sepConj_mono_left (regionsOwn ro ∗ R) hfwd) ?_
                refine Entails.trans (bupd_frame_r _ (regionsOwn ro ∗ R)) ?_
                exact bupd_mono (by sep_perm)
              · apply wpOps_step
                refine ⟨Rrw ∗ regionsOwn ro ∗ R, Or.inl Entails.rfl, ?_⟩
                refine wpOps.conseq ?_ (ih (rw := rw1) (oidx := oidx) ?_ ?_)
                · exact Entails.trans (by sep_perm)
                    (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ R) hbwd) (by sep_perm))
                · intro oracle
                  rcases hstep oracle with ⟨env', rw', oidx', h⟩
                  simp only [evalStateOpsOracle, bind, Option.bind, hwrite] at h
                  exact ⟨env', rw', oidx', h⟩
                · intro oracle env' rw' oidx' h
                  apply hk oracle env' rw' oidx'
                  simp only [evalStateOpsOracle, bind, Option.bind, hwrite]
                  exact h
      | storePair64 addrIdx val1Idx val2Idx =>
          let bs1 := Arm64.leBytes64 (envGet env val1Idx).as64
          let bs2 := Arm64.leBytes64 (envGet env val2Idx).as64
          cases hwrite : writeRWRegions rw (envGet env addrIdx).as64 (bs1 ++ bs2) with
          | none =>
              rcases hstep (fun _ => 0#64) with ⟨_, _, _, h⟩
              simp [evalStateOpsOracle, hwrite, bs1, bs2] at h
          | some rw1 =>
              rcases writeRWRegions_sound hwrite with ⟨Rrw, hfwd, hbwd⟩
              have hlen1 : bs1.length = 8 := rfl
              have hlen2 : bs2.length = 8 := rfl
              have hlen16 : (bs1 ++ bs2).length = 16 := rfl
              rw [hlen16] at hfwd
              apply wpOps_step
              refine ⟨Rrw ∗ regionsOwn ro ∗ R, ?_, ?_⟩
              · refine Entails.trans (sepConj_mono_left (regionsOwn ro ∗ R) hfwd) ?_
                refine Entails.trans (bupd_frame_r _ (regionsOwn ro ∗ R)) ?_
                exact bupd_mono (by sep_perm)
              · refine wpOps.conseq ?_ (ih (rw := rw1) (oidx := oidx) ?_ ?_)
                · have hjoin :
                      (ptsTo (envGet env addrIdx).as64 .full bs1 ∗
                       ptsTo ((envGet env addrIdx).as64 + 8#64) .full bs2) =
                        ptsTo (envGet env addrIdx).as64 .full (bs1 ++ bs2) := by
                    have happ := ptsTo_append (addr := (envGet env addrIdx).as64) (dq := .full)
                      (bs1 := bs1) (bs2 := bs2) (by rw [hlen1, hlen2]; decide)
                    rw [hlen1] at happ
                    exact happ.symm
                  have hperm :
                      (ptsTo (envGet env addrIdx).as64 .full bs1 ∗
                       ptsTo ((envGet env addrIdx).as64 + 8#64) .full bs2 ∗
                       Rrw ∗ regionsOwn ro ∗ R) =
                      ((ptsTo (envGet env addrIdx).as64 .full bs1 ∗
                        ptsTo ((envGet env addrIdx).as64 + 8#64) .full bs2) ∗
                       Rrw ∗ regionsOwn ro ∗ R) := by sep_perm
                  rw [hperm, hjoin]
                  exact Entails.trans (by sep_perm)
                    (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ R) hbwd) (by sep_perm))
                · intro oracle
                  rcases hstep oracle with ⟨env', rw', oidx', h⟩
                  simp only [evalStateOpsOracle, bind, Option.bind] at h
                  change (writeRWRegions rw (envGet env addrIdx).as64 (bs1 ++ bs2)).bind _ = _ at h
                  rw [hwrite] at h
                  exact ⟨env', rw', oidx', h⟩
                · intro oracle env' rw' oidx' h
                  apply hk oracle env' rw' oidx'
                  simp only [evalStateOpsOracle, bind, Option.bind]
                  change (writeRWRegions rw (envGet env addrIdx).as64 (bs1 ++ bs2)).bind _ = _
                  rw [hwrite]
                  exact h
      | loadQ _ | loadPairQ _ | loadVecN _ _ _ | storeD _ _ | storeQ _ _ | storePairQ _ _ _ | storeVecN _ _ _
      | loadAtomic _ _ _ | storeAtomic _ _ _ | atomicRmw _ _ _ _ _ | cas _ _ _ _ _ | stxr _ _ _
      | call _ _ _ | callIndirect _ _ _ =>
          rcases hstep (fun _ => 0#64) with ⟨_, _, _, h⟩
          simp [evalStateOpsOracle] at h

/-- Once-and-for-all soundness of `evalStateFuelOracle` into `IRReaches` (quantified over all
    `oracle : Nat → BitVec 64`). -/
theorem evalStateFuelOracle_sound {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {post : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args : List Val}
    {rw : List RWRegion} {oidx : Nat} {R : SepProp}
    (heval : ∀ oracle : Nat → BitVec 64,
      ∃ retVals rw' oidx',
        evalStateFuelOracle fn callees.symAddr (sepRegionsToMem ro) oracle fuel bid args rw oidx =
          some (retVals, rw', oidx') ∧
        (rwRegionsOwn rw' ∗ regionsOwn ro ∗ R ⊢ post retVals)) :
    IRReaches fn callees ab post bid args (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) := by
  induction fuel generalizing bid args rw oidx with
  | zero =>
      rcases heval (fun _ => 0#64) with ⟨_, _, _, h, _⟩
      simp [evalStateFuelOracle] at h
  | succ fuel ih =>
      cases hblk : fn.blocks[bid]? with
      | none =>
          rcases heval (fun _ => 0#64) with ⟨_, _, _, h, _⟩
          simp [evalStateFuelOracle, hblk] at h
      | some blk =>
          apply IRReaches.step hblk
          dsimp only [wpBlock]
          refine evalStateOpsOracle_sound (oidx := oidx) ?_ ?_
          · intro oracle
            rcases heval oracle with ⟨retVals, rw', oidx', h, _⟩
            simp only [evalStateFuelOracle, bind, Option.bind, hblk] at h
            cases hops : evalStateOpsOracle callees.symAddr (sepRegionsToMem ro) oracle
                blk.ops args.reverse rw oidx with
            | none => simp [hops] at h
            | some st => exact ⟨st.1, st.2.1, st.2.2, rfl⟩
          · intro oracle0 env rw1 oidx1 hops
            apply wpOps.nil
            cases hterm : blk.term with
            | ret vs =>
                rcases heval oracle0 with ⟨retVals, rw', oidx', h, hpost⟩
                simp only [evalStateFuelOracle, bind, Option.bind, hblk, hops, hterm,
                  Option.some.injEq, Prod.mk.injEq] at h
                rcases h with ⟨hret, hrw, _⟩
                subst hrw
                dsimp only [wpTerm]
                rw [hret]
                exact hpost
            | jump tgt jargs =>
                dsimp only [wpTerm]
                refine ih (rw := rw1) (oidx := oidx1) fun oracle1 => ?_
                let os := oracleSplice oracle0 oracle1 oidx1
                rcases heval os with ⟨retVals, rw', oidx', h, hpost⟩
                have hops' : evalStateOpsOracle callees.symAddr (sepRegionsToMem ro) os
                    blk.ops args.reverse rw oidx = some (env, rw1, oidx1) :=
                  evalStateOpsOracle_congr_lt hops fun i hi => by
                    simp [os, oracleSplice, hi]
                simp only [evalStateFuelOracle, bind, Option.bind, hblk, hops', hterm] at h
                rw [evalStateFuelOracle_congr_ge (oracle2 := oracle1)
                  (fun i hi => by simp [os, oracleSplice, show ¬ (i < oidx1) by omega])] at h
                exact ⟨retVals, rw', oidx', h, hpost⟩
            | condBr c tTgt tArgs fTgt fArgs =>
                dsimp only [wpTerm]
                constructor
                · intro ht
                  refine ih (rw := rw1) (oidx := oidx1) fun oracle1 => ?_
                  let os := oracleSplice oracle0 oracle1 oidx1
                  rcases heval os with ⟨retVals, rw', oidx', h, hpost⟩
                  have hops' : evalStateOpsOracle callees.symAddr (sepRegionsToMem ro) os
                      blk.ops args.reverse rw oidx = some (env, rw1, oidx1) :=
                    evalStateOpsOracle_congr_lt hops fun i hi => by
                      simp [os, oracleSplice, hi]
                  simp only [evalStateFuelOracle, bind, Option.bind, hblk, hops', hterm,
                    ht, ↓reduceIte] at h
                  rw [evalStateFuelOracle_congr_ge (oracle2 := oracle1)
                    (fun i hi => by simp [os, oracleSplice, show ¬ (i < oidx1) by omega])] at h
                  exact ⟨retVals, rw', oidx', h, hpost⟩
                · intro hf
                  refine ih (rw := rw1) (oidx := oidx1) fun oracle1 => ?_
                  let os := oracleSplice oracle0 oracle1 oidx1
                  rcases heval os with ⟨retVals, rw', oidx', h, hpost⟩
                  have hops' : evalStateOpsOracle callees.symAddr (sepRegionsToMem ro) os
                      blk.ops args.reverse rw oidx = some (env, rw1, oidx1) :=
                    evalStateOpsOracle_congr_lt hops fun i hi => by
                      simp [os, oracleSplice, hi]
                  simp only [evalStateFuelOracle, bind, Option.bind, hblk, hops', hterm,
                    hf, Bool.false_eq_true, ↓reduceIte] at h
                  rw [evalStateFuelOracle_congr_ge (oracle2 := oracle1)
                    (fun i hi => by simp [os, oracleSplice, show ¬ (i < oidx1) by omega])] at h
                  exact ⟨retVals, rw', oidx', h, hpost⟩
            | switch scrut cases =>
                cases hsw : lookupSwitch (envGet env scrut).as64 cases with
                | none =>
                    rcases heval oracle0 with ⟨_, _, _, h, _⟩
                    simp [evalStateFuelOracle, hblk, hops, hterm, hsw] at h
                | some arm =>
                    rcases arm with ⟨tgt, jargs⟩
                    dsimp only [wpTerm]
                    refine wpSwitch_of_lookupSwitch hsw
                      (ih (rw := rw1) (oidx := oidx1) fun oracle1 => ?_)
                    let os := oracleSplice oracle0 oracle1 oidx1
                    rcases heval os with ⟨retVals, rw', oidx', h, hpost⟩
                    have hops' : evalStateOpsOracle callees.symAddr (sepRegionsToMem ro) os
                        blk.ops args.reverse rw oidx = some (env, rw1, oidx1) :=
                      evalStateOpsOracle_congr_lt hops fun i hi => by
                        simp [os, oracleSplice, hi]
                    simp only [evalStateFuelOracle, bind, Option.bind, hblk, hops', hterm, hsw] at h
                    rw [evalStateFuelOracle_congr_ge (oracle2 := oracle1)
                      (fun i hi => by simp [os, oracleSplice, show ¬ (i < oidx1) by omega])] at h
                    exact ⟨retVals, rw', oidx', h, hpost⟩
            | tailCall _ _ | callNoRet _ _ | tailCallIndirect _ _ | unreachable =>
                rcases heval oracle0 with ⟨_, _, _, h, _⟩
                simp [evalStateFuelOracle, hblk, hops, hterm] at h

/-! ## Private Argument-Packing Helpers -/

private theorem oraclePackArgs_length :
    ∀ {n i : Nat} {rb0 rb : MachineRegs} {args : List Val},
      packArgsAux rb0 i n args = some rb → args.length = n
  | 0, _, _, _, [], _ => rfl
  | 0, _, _, _, _ :: _, h => by simp [packArgsAux] at h
  | _ + 1, _, _, _, [], h => by simp [packArgsAux] at h
  | _ + 1, _, _, _, .i64 _ :: _, h => by
      simp only [packArgsAux] at h
      simp [oraclePackArgs_length h]
  | _ + 1, _, _, _, .i32 _ :: _, h
  | _ + 1, _, _, _, .v128 _ :: _, h
  | _ + 1, _, _, _, .flags _ :: _, h => by simp [packArgsAux] at h

private theorem oraclePackArgs_nil_inv {rb0 rb : MachineRegs} {i : Nat} {args : List Val}
    (h : packArgsAux rb0 i 0 args = some rb) : args = [] ∧ rb0 = rb := by
  cases args with
  | nil => simp [packArgsAux] at h; exact ⟨rfl, h⟩
  | cons _ _ => simp [packArgsAux] at h

private theorem oraclePackArgs_cons_inv {rb0 rb : MachineRegs} {i n : Nat} {args : List Val}
    (h : packArgsAux rb0 i (n + 1) args = some rb) :
    ∃ (x : BitVec 64) (rest : List Val),
      args = .i64 x :: rest ∧
      packArgsAux (rb0.writeReg64 (.gpr (BitVec.ofNat 5 i)) x) (i + 1) n rest = some rb := by
  cases args with
  | nil => simp [packArgsAux] at h
  | cons v rest =>
      cases v with
      | i64 x => exact ⟨x, rest, rfl, h⟩
      | i32 _ | v128 _ | flags _ => simp [packArgsAux] at h

private theorem oraclePackArgs_readCallArgVals {n : Nat} (hn : n ≤ 8)
    {args : List Val} {rb : MachineRegs}
    (hpack : packArgsAux {} 0 n args = some rb) :
    args = readCallArgVals rb n ∧ regsOfArgs args = rb := by
  have hlen : args.length = n := oraclePackArgs_length hpack
  have hregs : regsOfArgs args = rb := by
    rw [regsOfArgs_eq_packArgsAux, hlen, hpack]
    rfl
  refine ⟨?_, hregs⟩
  rcases n with _ | _ | _ | _ | _ | _ | _ | _ | _ | n
  · rcases oraclePackArgs_nil_inv hpack with ⟨rfl, rfl⟩; rfl
  · rcases oraclePackArgs_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases oraclePackArgs_nil_inv h0 with ⟨rfl, rfl⟩; rfl
  · rcases oraclePackArgs_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases oraclePackArgs_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases oraclePackArgs_nil_inv h1 with ⟨rfl, rfl⟩; rfl
  · rcases oraclePackArgs_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases oraclePackArgs_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases oraclePackArgs_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases oraclePackArgs_nil_inv h2 with ⟨rfl, rfl⟩; rfl
  · rcases oraclePackArgs_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases oraclePackArgs_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases oraclePackArgs_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases oraclePackArgs_cons_inv h2 with ⟨a3, _, rfl, h3⟩
    rcases oraclePackArgs_nil_inv h3 with ⟨rfl, rfl⟩; rfl
  · rcases oraclePackArgs_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases oraclePackArgs_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases oraclePackArgs_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases oraclePackArgs_cons_inv h2 with ⟨a3, _, rfl, h3⟩
    rcases oraclePackArgs_cons_inv h3 with ⟨a4, _, rfl, h4⟩
    rcases oraclePackArgs_nil_inv h4 with ⟨rfl, rfl⟩; rfl
  · rcases oraclePackArgs_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases oraclePackArgs_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases oraclePackArgs_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases oraclePackArgs_cons_inv h2 with ⟨a3, _, rfl, h3⟩
    rcases oraclePackArgs_cons_inv h3 with ⟨a4, _, rfl, h4⟩
    rcases oraclePackArgs_cons_inv h4 with ⟨a5, _, rfl, h5⟩
    rcases oraclePackArgs_nil_inv h5 with ⟨rfl, rfl⟩; rfl
  · rcases oraclePackArgs_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases oraclePackArgs_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases oraclePackArgs_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases oraclePackArgs_cons_inv h2 with ⟨a3, _, rfl, h3⟩
    rcases oraclePackArgs_cons_inv h3 with ⟨a4, _, rfl, h4⟩
    rcases oraclePackArgs_cons_inv h4 with ⟨a5, _, rfl, h5⟩
    rcases oraclePackArgs_cons_inv h5 with ⟨a6, _, rfl, h6⟩
    rcases oraclePackArgs_nil_inv h6 with ⟨rfl, rfl⟩; rfl
  · rcases oraclePackArgs_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases oraclePackArgs_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases oraclePackArgs_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases oraclePackArgs_cons_inv h2 with ⟨a3, _, rfl, h3⟩
    rcases oraclePackArgs_cons_inv h3 with ⟨a4, _, rfl, h4⟩
    rcases oraclePackArgs_cons_inv h4 with ⟨a5, _, rfl, h5⟩
    rcases oraclePackArgs_cons_inv h5 with ⟨a6, _, rfl, h6⟩
    rcases oraclePackArgs_cons_inv h6 with ⟨a7, _, rfl, h7⟩
    rcases oraclePackArgs_nil_inv h7 with ⟨rfl, rfl⟩; rfl
  · omega

/-! ## `IRFnOk` & End-to-End `CodeAtom → AbiCallOk` Bridges for Oracle Evaluators -/

/-- Prove `IRFnOk` for any `argCount ≤ 8` oracle-passing read-only function (`retCount = 1`)
    whose return value `retFn rb` is proved independent of `oracle`. -/
theorem irFnOk_of_evalPureFuelOracle {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion}
    {retFn : MachineRegs → BitVec 64}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      ∀ oracle : Nat → BitVec 64,
        ∃ oidx',
          evalPureFuelOracle fn callees.symAddr (sepRegionsToMem (regsOf rb)) oracle
            (fuelOf rb) fn.entry (readCallArgVals rb argCount) 0 =
            some ([.i64 (retFn rb)], oidx')) :
    IRFnOk fn callees (abiCallSpec argCount 1 (pureAbiSpec stackNeed preP regsOf retFn)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, pureAbiSpec]
      rcases oraclePackArgs_readCallArgVals harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      refine IRReaches.conseq (P' := regionsOwn (regsOf rb) ∗ emp) (by sep_perm) ?_
      refine evalPureFuelOracle_sound (oidx := 0) (fuel := fuelOf rb) fun oracle => ?_
      rcases heval rb hpre oracle with ⟨oidx', hev⟩
      rw [← hargs] at hev
      refine ⟨[.i64 (retFn rb)], oidx', hev, ?_⟩
      change regionsOwn (regsOf rb) ∗ emp ⊢
        ⌜retFn rb = retFn (regsOfArgs args)⌝ ∗ regionsOwn (regsOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm) (pure_sepConj_intro_left rfl Entails.rfl)

/-- Prove `IRFnOk` for any `argCount ≤ 8` oracle-passing relational 2-register (`x0`, `x1`)
    read-only function whose relation `retRel` holds for every `oracle`. -/
theorem irFnOk_of_evalPureFuelOracle_pairRel {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      ∀ oracle : Nat → BitVec 64,
        ∃ r0 r1 oidx',
          evalPureFuelOracle fn callees.symAddr (sepRegionsToMem (regsOf rb)) oracle
            (fuelOf rb) fn.entry (readCallArgVals rb argCount) 0 =
            some ([.i64 r0, .i64 r1], oidx') ∧
          retRel rb r0 r1) :
    IRFnOk fn callees
      (abiCallSpec argCount 2 (purePairRelAbiSpec stackNeed preP regsOf retRel)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, purePairRelAbiSpec]
      rcases oraclePackArgs_readCallArgVals harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      refine IRReaches.conseq (P' := regionsOwn (regsOf rb) ∗ emp) (by sep_perm) ?_
      refine evalPureFuelOracle_sound (oidx := 0) (fuel := fuelOf rb) fun oracle => ?_
      rcases heval rb hpre oracle with ⟨r0, r1, oidx', hev, hrel⟩
      rw [← hargs] at hev
      refine ⟨[.i64 r0, .i64 r1], oidx', hev, ?_⟩
      change regionsOwn (regsOf rb) ∗ emp ⊢
        ⌜retRel (regsOfArgs args) r0 r1⌝ ∗ regionsOwn (regsOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm) (pure_sepConj_intro_left hrel Entails.rfl)

/-- Prove `IRFnOk` for any `argCount ≤ 8` oracle-passing state function (`retCount = 1`) whose
    return value `retFn rb` and output state `rwOut rb` are proved independent of `oracle`. -/
theorem irFnOk_of_evalStateFuelOracle {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      ∀ oracle : Nat → BitVec 64,
        ∃ oidx',
          evalStateFuelOracle fn callees.symAddr (sepRegionsToMem (roOf rb)) oracle
            (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) 0 =
            some ([.i64 (retFn rb)], rwOut rb, oidx')) :
    IRFnOk fn callees
      (abiCallSpec argCount 1 (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, stateAbiSpec]
      rcases oraclePackArgs_readCallArgVals harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      refine IRReaches.conseq (P' := rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp)
        (by sep_perm) ?_
      refine evalStateFuelOracle_sound (oidx := 0) (fuel := fuelOf rb) fun oracle => ?_
      rcases heval rb hpre oracle with ⟨oidx', hev⟩
      rw [← hargs] at hev
      refine ⟨[.i64 (retFn rb)], rwOut rb, oidx', hev, ?_⟩
      change rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ emp ⊢
        ⌜retFn rb = retFn (regsOfArgs args)⌝ ∗
          rwRegionsOwn (rwOut (regsOfArgs args)) ∗ regionsOwn (roOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm) (pure_sepConj_intro_left rfl Entails.rfl)

/-- Prove `IRFnOk` for any `argCount ≤ 8` oracle-passing relational 2-register (`x0`, `x1`)
    state function whose `retRel` and `rwOut` hold for every `oracle`. -/
theorem irFnOk_of_evalStateFuelOracle_pairRel {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      ∀ oracle : Nat → BitVec 64,
        ∃ r0 r1 oidx',
          evalStateFuelOracle fn callees.symAddr (sepRegionsToMem (roOf rb)) oracle
            (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) 0 =
            some ([.i64 r0, .i64 r1], rwOut rb, oidx') ∧
          retRel rb r0 r1) :
    IRFnOk fn callees
      (abiCallSpec argCount 2
        (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, statePairRelAbiSpec]
      rcases oraclePackArgs_readCallArgVals harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      refine IRReaches.conseq (P' := rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp)
        (by sep_perm) ?_
      refine evalStateFuelOracle_sound (oidx := 0) (fuel := fuelOf rb) fun oracle => ?_
      rcases heval rb hpre oracle with ⟨r0, r1, oidx', hev, hrel⟩
      rw [← hargs] at hev
      refine ⟨[.i64 r0, .i64 r1], rwOut rb, oidx', hev, ?_⟩
      change rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ emp ⊢
        ⌜retRel (regsOfArgs args) r0 r1⌝ ∗
          rwRegionsOwn (rwOut (regsOfArgs args)) ∗ regionsOwn (roOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm) (pure_sepConj_intro_left hrel Entails.rfl)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for oracle-passing pure / read-only
    functions (`retCount = 1`). Requires `heval` to hold for every `oracle : Nat → BitVec 64`. -/
theorem liftFnAtom_pureOracle_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (regsOf : MachineRegs → List SepRegion)
    (retFn : MachineRegs → BitVec 64)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retFn))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∀ oracle : Nat → BitVec 64,
        ∃ oidx',
          evalPureFuelOracle fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (regsOf rb)) oracle
            (fuelOf rb) fn.entry (readCallArgVals rb argCount) 0 =
            some ([.i64 (retFn rb)], oidx'))
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retFn) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retFn)
    argCount 1
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalPureFuelOracle harg hnoAllocas heval)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for oracle-passing relational 2-register
    (`x0`, `x1`) pure / read-only functions. -/
theorem liftFnAtom_pureOracle_pairRel_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (regsOf : MachineRegs → List SepRegion)
    (retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 2)
    (honly : OnlyArgsRets argCount 2
      (purePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∀ oracle : Nat → BitVec 64,
        ∃ r0 r1 oidx',
          evalPureFuelOracle fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (regsOf rb)) oracle
            (fuelOf rb) fn.entry (readCallArgVals rb argCount) 0 =
            some ([.i64 r0, .i64 r1], oidx') ∧
          retRel rb r0 r1)
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (hret : 2 ≤ 2 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (purePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retRel) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (purePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retRel)
    argCount 2
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalPureFuelOracle_pairRel harg hnoAllocas heval)
    hret

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for oracle-passing state functions
    (`retCount = 1`). Requires `heval` to hold for every `oracle : Nat → BitVec 64`. -/
theorem liftFnAtom_stateOracle_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retFn : MachineRegs → BitVec 64)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∀ oracle : Nat → BitVec 64,
        ∃ oidx',
          evalStateFuelOracle fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb)) oracle
            (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) 0 =
            some ([.i64 (retFn rb)], rwOut rb, oidx'))
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn retFn rwOut)
    argCount 1
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuelOracle harg hnoAllocas heval)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for oracle-passing relational 2-register
    (`x0`, `x1`) state functions. Requires `heval` to hold for every `oracle : Nat → BitVec 64`. -/
theorem liftFnAtom_stateOracle_pairRel_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 2)
    (honly : OnlyArgsRets argCount 2
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∀ oracle : Nat → BitVec 64,
        ∃ r0 r1 oidx',
          evalStateFuelOracle fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb)) oracle
            (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) 0 =
            some ([.i64 r0, .i64 r1], rwOut rb, oidx') ∧
          retRel rb r0 r1)
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (hret : 2 ≤ 2 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn retRel rwOut)
    argCount 2
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuelOracle_pairRel harg hnoAllocas heval)
    hret

end VDec.Extract
