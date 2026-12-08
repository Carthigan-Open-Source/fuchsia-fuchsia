/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.State
public import ProofLib.BV.EvalPureSimdExt

/-!
# Effect-Polymorphic Monadic Extractor over `LowIR` (`VDec.Extract.Monadic`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Generalizes `VDec.Extract.State` to a free monad `MProg` carrying concrete memory
  read/write effects (`readMem`, `readMem16`, `writeMem`), nondeterministic `undef64` values,
  and `LowIR` call/tail-call effects (`call`, `callIndirect`, `tailCall`, `tailCallIndirect`,
  `callNoRet`). Supports all `LowIR` `.pure` ops (including escaped stack `.allocaAddr`),
  `.undef64`, full 128-bit SIMD loads/stores (`.loadQ`, `.storeD`, `.storeQ`), direct/indirect
  calls, tail calls, and scoped stack-alloca regions (`allocasToRWRegions`, `AllocaRegionsMatch`).
-/

public section

set_option autoImplicit false

/-- Bridge `VDec.IR.evalSimdTblVal` directly to `Carbon.evalSimdTblVal` (definitionally identical)
    so `Carbon.evalSimdTblVal_tbl1` and other `ProofLib.BV` table-lookup lemmas apply directly. -/
@[simp] theorem VDec.IR.evalSimdTblVal_eq_carbon (q : Bool) (len : BitVec 2) (isTbx : Bool)
    (t0 t1 t2 t3 idxV vd : BitVec 128) :
    VDec.IR.evalSimdTblVal q len isTbx t0 t1 t2 t3 idxV vd =
      Carbon.evalSimdTblVal q len isTbx t0 t1 t2 t3 idxV vd := rfl

namespace VDec.Extract

open Arm64 VDec.IR

/-! ## Effect-Polymorphic Free Monad `MProg` -/

/-- Shallow effect tree representing a `LowIR` computation over disjoint read-only / read-write
    memory regions and `LowIR` call effects.

    Memory operations (`readMem`, `readMem16`, `writeMem`) are concrete physical effects interpreted
    purely over `(ro, rw)` by both `evalMProgPure` and `MProgOk`, while call operations (`call`,
    `callIndirect`, `tailCall`, `tailCallIndirect`, `callNoRet`) are discharged against a
    `CalleeEnv` inside `MProgOk`. -/
inductive MProg (α : Type) : Type where
  | ret (a : α)
  | fail
  | undef64 (k : BitVec 64 → MProg α)
  | readMem (addr : BitVec 64) (w : MemWidth) (k : List (BitVec 8) → MProg α)
  | readMem16 (addr : BitVec 64) (k : List (BitVec 8) → MProg α)
  | readMem32 (addr : BitVec 64) (k : List (BitVec 8) → MProg α)
  | readMemN (addr : BitVec 64) (len : Nat) (k : List (BitVec 8) → MProg α)
  | writeMem (addr : BitVec 64) (patch : List (BitVec 8)) (k : MProg α)
  | readAtomic (addr : BitVec 64) (w : MemWidth) (k : List (BitVec 8) → MProg α)
  | writeAtomic (addr : BitVec 64) (w : MemWidth) (patch : List (BitVec 8)) (k : MProg α)
  | atomicRmwOp (op : AtomicRmwOp) (w : MemWidth) (addr val : BitVec 64) (k : List (BitVec 8) → MProg α)
  | casOp (w : MemWidth) (addr cmp newVal : BitVec 64) (k : List (BitVec 8) → MProg α)
  | stxrOp (w : MemWidth) (addr : BitVec 64) (patch : List (BitVec 8)) (k : BitVec 32 → MProg α)
  | call (sym : SymId) (args : List Val) (retCount : Nat) (k : List Val → MProg α)
  | callIndirect (target : BitVec 64) (args : List Val) (retCount : Nat) (k : List Val → MProg α)
  | tailCall (sym : SymId) (args : List Val)
  | tailCallIndirect (target : BitVec 64) (args : List Val)
  | callNoRet (sym : SymId) (args : List Val)

namespace MProg

/-- Sequential composition of `MProg` effect trees. -/
@[expose] def bind {α β : Type} : MProg α → (α → MProg β) → MProg β
  | .ret a, f => f a
  | .fail, _ => .fail
  | .undef64 k, f => .undef64 (fun v => bind (k v) f)
  | .readMem addr w k, f => .readMem addr w (fun bs => bind (k bs) f)
  | .readMem16 addr k, f => .readMem16 addr (fun bs => bind (k bs) f)
  | .readMem32 addr k, f => .readMem32 addr (fun bs => bind (k bs) f)
  | .readMemN addr len k, f => .readMemN addr len (fun bs => bind (k bs) f)
  | .writeMem addr patch k, f => .writeMem addr patch (bind k f)
  | .readAtomic addr w k, f => .readAtomic addr w (fun bs => bind (k bs) f)
  | .writeAtomic addr w patch k, f => .writeAtomic addr w patch (bind k f)
  | .atomicRmwOp op w addr val k, f => .atomicRmwOp op w addr val (fun bs => bind (k bs) f)
  | .casOp w addr cmp newVal k, f => .casOp w addr cmp newVal (fun bs => bind (k bs) f)
  | .stxrOp w addr patch k, f => .stxrOp w addr patch (fun st => bind (k st) f)
  | .call sym args rc k, f => .call sym args rc (fun rv => bind (k rv) f)
  | .callIndirect target args rc k, f => .callIndirect target args rc (fun rv => bind (k rv) f)
  | .tailCall sym args, _ => .tailCall sym args
  | .tailCallIndirect target args, _ => .tailCallIndirect target args
  | .callNoRet sym args, _ => .callNoRet sym args

/-- Functorial map over `MProg`. -/
@[expose] def map {α β : Type} (f : α → β) (p : MProg α) : MProg β :=
  p.bind (fun a => .ret (f a))

instance : Monad MProg where
  pure := MProg.ret
  bind := MProg.bind

@[simp] theorem ret_bind {α β : Type} (a : α) (f : α → MProg β) :
    (MProg.ret a).bind f = f a := rfl

@[simp] theorem fail_bind {α β : Type} (f : α → MProg β) :
    (MProg.fail : MProg α).bind f = .fail := rfl

@[simp] theorem undef64_bind {α β : Type} (k : BitVec 64 → MProg α) (f : α → MProg β) :
    (MProg.undef64 k).bind f = .undef64 (fun v => (k v).bind f) := rfl

@[simp] theorem readMem_bind {α β : Type} (addr : BitVec 64) (w : MemWidth)
    (k : List (BitVec 8) → MProg α) (f : α → MProg β) :
    (MProg.readMem addr w k).bind f = .readMem addr w (fun bs => (k bs).bind f) := rfl

@[simp] theorem readMem16_bind {α β : Type} (addr : BitVec 64)
    (k : List (BitVec 8) → MProg α) (f : α → MProg β) :
    (MProg.readMem16 addr k).bind f = .readMem16 addr (fun bs => (k bs).bind f) := rfl

@[simp] theorem readMem32_bind {α β : Type} (addr : BitVec 64)
    (k : List (BitVec 8) → MProg α) (f : α → MProg β) :
    (MProg.readMem32 addr k).bind f = .readMem32 addr (fun bs => (k bs).bind f) := rfl

@[simp] theorem readMemN_bind {α β : Type} (addr : BitVec 64) (len : Nat)
    (k : List (BitVec 8) → MProg α) (f : α → MProg β) :
    (MProg.readMemN addr len k).bind f = .readMemN addr len (fun bs => (k bs).bind f) := rfl

@[simp] theorem writeMem_bind {α β : Type} (addr : BitVec 64) (patch : List (BitVec 8))
    (k : MProg α) (f : α → MProg β) :
    (MProg.writeMem addr patch k).bind f = .writeMem addr patch (k.bind f) := rfl

@[simp] theorem readAtomic_bind {α β : Type} (addr : BitVec 64) (w : MemWidth)
    (k : List (BitVec 8) → MProg α) (f : α → MProg β) :
    (MProg.readAtomic addr w k).bind f = .readAtomic addr w (fun bs => (k bs).bind f) := rfl

@[simp] theorem writeAtomic_bind {α β : Type} (addr : BitVec 64) (w : MemWidth)
    (patch : List (BitVec 8)) (k : MProg α) (f : α → MProg β) :
    (MProg.writeAtomic addr w patch k).bind f = .writeAtomic addr w patch (k.bind f) := rfl

@[simp] theorem atomicRmwOp_bind {α β : Type} (op : AtomicRmwOp) (w : MemWidth)
    (addr val : BitVec 64) (k : List (BitVec 8) → MProg α) (f : α → MProg β) :
    (MProg.atomicRmwOp op w addr val k).bind f =
      .atomicRmwOp op w addr val (fun bs => (k bs).bind f) := rfl

@[simp] theorem casOp_bind {α β : Type} (w : MemWidth) (addr cmp newVal : BitVec 64)
    (k : List (BitVec 8) → MProg α) (f : α → MProg β) :
    (MProg.casOp w addr cmp newVal k).bind f =
      .casOp w addr cmp newVal (fun bs => (k bs).bind f) := rfl

@[simp] theorem stxrOp_bind {α β : Type} (w : MemWidth) (addr : BitVec 64)
    (patch : List (BitVec 8)) (k : BitVec 32 → MProg α) (f : α → MProg β) :
    (MProg.stxrOp w addr patch k).bind f =
      .stxrOp w addr patch (fun st => (k st).bind f) := rfl

@[simp] theorem call_bind {α β : Type} (sym : SymId) (args : List Val) (rc : Nat)
    (k : List Val → MProg α) (f : α → MProg β) :
    (MProg.call sym args rc k).bind f = .call sym args rc (fun rv => (k rv).bind f) := rfl

@[simp] theorem callIndirect_bind {α β : Type} (target : BitVec 64) (args : List Val) (rc : Nat)
    (k : List Val → MProg α) (f : α → MProg β) :
    (MProg.callIndirect target args rc k).bind f =
      .callIndirect target args rc (fun rv => (k rv).bind f) := rfl

@[simp] theorem tailCall_bind {α β : Type} (sym : SymId) (args : List Val) (f : α → MProg β) :
    (MProg.tailCall sym args : MProg α).bind f = .tailCall sym args := rfl

@[simp] theorem tailCallIndirect_bind {α β : Type} (target : BitVec 64) (args : List Val)
    (f : α → MProg β) :
    (MProg.tailCallIndirect target args : MProg α).bind f = .tailCallIndirect target args := rfl

@[simp] theorem callNoRet_bind {α β : Type} (sym : SymId) (args : List Val) (f : α → MProg β) :
    (MProg.callNoRet sym args : MProg α).bind f = .callNoRet sym args := rfl

@[simp] theorem bind_ret {α : Type} : ∀ p : MProg α, p.bind MProg.ret = p
  | .ret _ => rfl
  | .fail => rfl
  | .undef64 k => congrArg _ (funext fun v => bind_ret (k v))
  | .readMem _ _ k => congrArg _ (funext fun bs => bind_ret (k bs))
  | .readMem16 _ k => congrArg _ (funext fun bs => bind_ret (k bs))
  | .readMem32 _ k => congrArg _ (funext fun bs => bind_ret (k bs))
  | .readMemN _ _ k => congrArg _ (funext fun bs => bind_ret (k bs))
  | .writeMem _ _ k => congrArg _ (bind_ret k)
  | .readAtomic _ _ k => congrArg _ (funext fun bs => bind_ret (k bs))
  | .writeAtomic _ _ _ k => congrArg _ (bind_ret k)
  | .atomicRmwOp _ _ _ _ k => congrArg _ (funext fun bs => bind_ret (k bs))
  | .casOp _ _ _ _ k => congrArg _ (funext fun bs => bind_ret (k bs))
  | .stxrOp _ _ _ k => congrArg _ (funext fun st => bind_ret (k st))
  | .call _ _ _ k => congrArg _ (funext fun rv => bind_ret (k rv))
  | .callIndirect _ _ _ k => congrArg _ (funext fun rv => bind_ret (k rv))
  | .tailCall _ _ => rfl
  | .tailCallIndirect _ _ => rfl
  | .callNoRet _ _ => rfl

@[simp] theorem bind_assoc {α β γ : Type} :
    ∀ (p : MProg α) (f : α → MProg β) (g : β → MProg γ),
      (p.bind f).bind g = p.bind (fun a => (f a).bind g)
  | .ret _, _, _ => rfl
  | .fail, _, _ => rfl
  | .undef64 k, f, g => congrArg _ (funext fun v => bind_assoc (k v) f g)
  | .readMem _ _ k, f, g => congrArg _ (funext fun bs => bind_assoc (k bs) f g)
  | .readMem16 _ k, f, g => congrArg _ (funext fun bs => bind_assoc (k bs) f g)
  | .readMem32 _ k, f, g => congrArg _ (funext fun bs => bind_assoc (k bs) f g)
  | .readMemN _ _ k, f, g => congrArg _ (funext fun bs => bind_assoc (k bs) f g)
  | .writeMem _ _ k, f, g => congrArg _ (bind_assoc k f g)
  | .readAtomic _ _ k, f, g => congrArg _ (funext fun bs => bind_assoc (k bs) f g)
  | .writeAtomic _ _ _ k, f, g => congrArg _ (bind_assoc k f g)
  | .atomicRmwOp _ _ _ _ k, f, g => congrArg _ (funext fun bs => bind_assoc (k bs) f g)
  | .casOp _ _ _ _ k, f, g => congrArg _ (funext fun bs => bind_assoc (k bs) f g)
  | .stxrOp _ _ _ k, f, g => congrArg _ (funext fun st => bind_assoc (k st) f g)
  | .call _ _ _ k, f, g => congrArg _ (funext fun rv => bind_assoc (k rv) f g)
  | .callIndirect _ _ _ k, f, g => congrArg _ (funext fun rv => bind_assoc (k rv) f g)
  | .tailCall _ _, _, _ => rfl
  | .tailCallIndirect _ _, _, _ => rfl
  | .callNoRet _ _, _, _ => rfl

instance : LawfulMonad MProg :=
  LawfulMonad.mk' MProg
    (id_map := fun p => bind_ret p)
    (pure_bind := fun _ _ => rfl)
    (bind_assoc := fun p f g => bind_assoc p f g)

/-! ### Ergonomic Smart Constructors -/

/-- Nondeterministically choose an arbitrary 64-bit value (`Op.undef64`). -/
@[expose] def undef64M : MProg (BitVec 64) :=
  .undef64 .ret

/-- Read `w.bytes` bytes from `addr` (returning the raw little-endian byte list). -/
@[expose] def load (addr : BitVec 64) (w : MemWidth) : MProg (List (BitVec 8)) :=
  .readMem addr w .ret

/-- Read 16 contiguous bytes from `addr` (returning the raw little-endian byte list). -/
@[expose] def load16 (addr : BitVec 64) : MProg (List (BitVec 8)) :=
  .readMem16 addr .ret

/-- Read 32 contiguous bytes from `addr` (returning the raw little-endian byte list). -/
@[expose] def load32 (addr : BitVec 64) : MProg (List (BitVec 8)) :=
  .readMem32 addr .ret

/-- Read `len` contiguous bytes from `addr` (returning the raw little-endian byte list). -/
@[expose] def loadN (addr : BitVec 64) (len : Nat) : MProg (List (BitVec 8)) :=
  .readMemN addr len .ret

/-- Write `patch` bytes at `addr` into a read-write region. -/
@[expose] def store (addr : BitVec 64) (patch : List (BitVec 8)) : MProg Unit :=
  .writeMem addr patch (.ret ())

/-- Atomically read `w.bytes` aligned bytes from `addr` (returning the raw little-endian bytes). -/
@[expose] def loadAtomic (addr : BitVec 64) (w : MemWidth) : MProg (List (BitVec 8)) :=
  .readAtomic addr w .ret

/-- Atomically write `patch` bytes of width `w` at aligned `addr` into a read-write region. -/
@[expose] def storeAtomic (addr : BitVec 64) (w : MemWidth) (patch : List (BitVec 8)) : MProg Unit :=
  .writeAtomic addr w patch (.ret ())

/-- Atomic read-modify-write at aligned `addr`, returning the old little-endian bytes. -/
@[expose] def atomicRmw (op : AtomicRmwOp) (w : MemWidth) (addr val : BitVec 64) :
    MProg (List (BitVec 8)) :=
  .atomicRmwOp op w addr val .ret

/-- Atomic compare-and-swap at aligned `addr`, returning the old little-endian bytes. -/
@[expose] def cas (w : MemWidth) (addr cmp newVal : BitVec 64) : MProg (List (BitVec 8)) :=
  .casOp w addr cmp newVal .ret

/-- Store-exclusive at aligned `addr`, returning status `0#32` (success) or `1#32` (retry). -/
@[expose] def stxr (w : MemWidth) (addr : BitVec 64) (patch : List (BitVec 8)) :
    MProg (BitVec 32) :=
  .stxrOp w addr patch .ret

/-- Invoke direct callee `sym` with `args` expecting `retCount` `i64` return values. -/
@[expose] def doCall (sym : SymId) (args : List Val) (retCount : Nat) : MProg (List Val) :=
  .call sym args retCount .ret

/-- Invoke indirect callee at `target` with `args` expecting `retCount` `i64` return values. -/
@[expose] def doCallIndirect (target : BitVec 64) (args : List Val) (retCount : Nat) :
    MProg (List Val) :=
  .callIndirect target args retCount .ret

/-- Lift an `Option` into `MProg`, mapping `none` to `.fail`. -/
@[expose] def ofOption {α : Type} : Option α → MProg α
  | some a => .ret a
  | none => .fail

/-- Convert typeclass `Bind.bind` on `MProg` to `MProg.bind` without expanding surrounding `let`s. -/
theorem bind_eq {α β : Type} (p : MProg α) (f : α → MProg β) :
    (p >>= f) = p.bind f := rfl

/-- Convert typeclass `Pure.pure` on `MProg` to `MProg.ret` without expanding surrounding `let`s. -/
theorem pure_eq {α : Type} (a : α) :
    (pure a : MProg α) = .ret a := rfl

/-- Convert typeclass `SeqRight.seqRight` on `MProg` to `MProg.bind` without expanding `let`s. -/
theorem seqRight_eq {α β : Type} (p : MProg α) (q : MProg β) :
    (p *> q) = p.bind (fun _ => q) := rfl

theorem undef64M_bind {β : Type} (f : BitVec 64 → MProg β) :
    MProg.undef64M.bind f = .undef64 f := rfl

theorem load_bind {β : Type} (addr : BitVec 64) (w : MemWidth)
    (f : List (BitVec 8) → MProg β) :
    (MProg.load addr w).bind f = .readMem addr w f := rfl

theorem load16_bind {β : Type} (addr : BitVec 64) (f : List (BitVec 8) → MProg β) :
    (MProg.load16 addr).bind f = .readMem16 addr f := rfl

theorem load32_bind {β : Type} (addr : BitVec 64) (f : List (BitVec 8) → MProg β) :
    (MProg.load32 addr).bind f = .readMem32 addr f := rfl

theorem loadN_bind {β : Type} (addr : BitVec 64) (len : Nat) (f : List (BitVec 8) → MProg β) :
    (MProg.loadN addr len).bind f = .readMemN addr len f := rfl

theorem store_bind {β : Type} (addr : BitVec 64) (patch : List (BitVec 8))
    (f : Unit → MProg β) :
    (MProg.store addr patch).bind f = .writeMem addr patch (f ()) := rfl

theorem loadAtomic_bind {β : Type} (addr : BitVec 64) (w : MemWidth)
    (f : List (BitVec 8) → MProg β) :
    (MProg.loadAtomic addr w).bind f = .readAtomic addr w f := rfl

theorem storeAtomic_bind {β : Type} (addr : BitVec 64) (w : MemWidth)
    (patch : List (BitVec 8)) (f : Unit → MProg β) :
    (MProg.storeAtomic addr w patch).bind f = .writeAtomic addr w patch (f ()) := rfl

theorem atomicRmw_bind {β : Type} (op : AtomicRmwOp) (w : MemWidth)
    (addr val : BitVec 64) (f : List (BitVec 8) → MProg β) :
    (MProg.atomicRmw op w addr val).bind f = .atomicRmwOp op w addr val f := rfl

theorem cas_bind {β : Type} (w : MemWidth) (addr cmp newVal : BitVec 64)
    (f : List (BitVec 8) → MProg β) :
    (MProg.cas w addr cmp newVal).bind f = .casOp w addr cmp newVal f := rfl

theorem stxr_bind {β : Type} (w : MemWidth) (addr : BitVec 64)
    (patch : List (BitVec 8)) (f : BitVec 32 → MProg β) :
    (MProg.stxr w addr patch).bind f = .stxrOp w addr patch f := rfl

theorem doCall_bind {β : Type} (sym : SymId) (args : List Val) (rc : Nat)
    (f : List Val → MProg β) :
    (MProg.doCall sym args rc).bind f = .call sym args rc f := rfl

theorem doCallIndirect_bind {β : Type} (target : BitVec 64) (args : List Val) (rc : Nat)
    (f : List Val → MProg β) :
    (MProg.doCallIndirect target args rc).bind f = .callIndirect target args rc f := rfl

@[simp] theorem bind_doCall {β : Type} (sym : SymId) (args : List Val) (rc : Nat)
    (f : List Val → MProg β) :
    (MProg.doCall sym args rc >>= f) = .call sym args rc f := rfl

@[simp] theorem bind_doCallIndirect {β : Type} (target : BitVec 64) (args : List Val) (rc : Nat)
    (f : List Val → MProg β) :
    (MProg.doCallIndirect target args rc >>= f) = .callIndirect target args rc f := rfl

@[simp] theorem bind_load {β : Type} (addr : BitVec 64) (w : MemWidth)
    (f : List (BitVec 8) → MProg β) :
    (MProg.load addr w >>= f) = .readMem addr w f := rfl

@[simp] theorem bind_load16 {β : Type} (addr : BitVec 64)
    (f : List (BitVec 8) → MProg β) :
    (MProg.load16 addr >>= f) = .readMem16 addr f := rfl

@[simp] theorem bind_load32 {β : Type} (addr : BitVec 64)
    (f : List (BitVec 8) → MProg β) :
    (MProg.load32 addr >>= f) = .readMem32 addr f := rfl

@[simp] theorem bind_store {β : Type} (addr : BitVec 64) (patch : List (BitVec 8))
    (f : Unit → MProg β) :
    (MProg.store addr patch >>= f) = .writeMem addr patch (f ()) := rfl

end MProg

/-- Perform one targeted, non-expanding head rewrite on `MProg.bind` / `Bind.bind` / `Pure.pure`
    without zeta-expanding surrounding `let` bindings. -/
syntax "mprog_bind_step" (" at " ident)? : tactic

macro_rules
  | `(tactic| mprog_bind_step) =>
      `(tactic| (first
        | rw [MProg.bind_eq]
        | rw [MProg.seqRight_eq]
        | rw [MProg.pure_eq]
        | rw [MProg.bind_assoc]
        | rw [MProg.ret_bind]
        | rw [MProg.fail_bind]
        | rw [MProg.undef64_bind]
        | rw [MProg.undef64M_bind]
        | rw [MProg.readMem_bind]
        | rw [MProg.load_bind]
        | rw [MProg.readMem16_bind]
        | rw [MProg.load16_bind]
        | rw [MProg.readMem32_bind]
        | rw [MProg.load32_bind]
        | rw [MProg.readMemN_bind]
        | rw [MProg.loadN_bind]
        | rw [MProg.writeMem_bind]
        | rw [MProg.store_bind]
        | rw [MProg.readAtomic_bind]
        | rw [MProg.loadAtomic_bind]
        | rw [MProg.writeAtomic_bind]
        | rw [MProg.storeAtomic_bind]
        | rw [MProg.atomicRmwOp_bind]
        | rw [MProg.atomicRmw_bind]
        | rw [MProg.casOp_bind]
        | rw [MProg.cas_bind]
        | rw [MProg.stxrOp_bind]
        | rw [MProg.stxr_bind]
        | rw [MProg.call_bind]
        | rw [MProg.doCall_bind]
        | rw [MProg.callIndirect_bind]
        | rw [MProg.doCallIndirect_bind]
        | rw [MProg.tailCall_bind]
        | rw [MProg.tailCallIndirect_bind]
        | rw [MProg.callNoRet_bind]))
  | `(tactic| mprog_bind_step at $h:ident) =>
      `(tactic| (first
        | rw [MProg.bind_eq] at $h:ident
        | rw [MProg.seqRight_eq] at $h:ident
        | rw [MProg.pure_eq] at $h:ident
        | rw [MProg.bind_assoc] at $h:ident
        | rw [MProg.ret_bind] at $h:ident
        | rw [MProg.fail_bind] at $h:ident
        | rw [MProg.undef64_bind] at $h:ident
        | rw [MProg.undef64M_bind] at $h:ident
        | rw [MProg.readMem_bind] at $h:ident
        | rw [MProg.load_bind] at $h:ident
        | rw [MProg.readMem16_bind] at $h:ident
        | rw [MProg.load16_bind] at $h:ident
        | rw [MProg.readMem32_bind] at $h:ident
        | rw [MProg.load32_bind] at $h:ident
        | rw [MProg.readMemN_bind] at $h:ident
        | rw [MProg.loadN_bind] at $h:ident
        | rw [MProg.writeMem_bind] at $h:ident
        | rw [MProg.store_bind] at $h:ident
        | rw [MProg.readAtomic_bind] at $h:ident
        | rw [MProg.loadAtomic_bind] at $h:ident
        | rw [MProg.writeAtomic_bind] at $h:ident
        | rw [MProg.storeAtomic_bind] at $h:ident
        | rw [MProg.atomicRmwOp_bind] at $h:ident
        | rw [MProg.atomicRmw_bind] at $h:ident
        | rw [MProg.casOp_bind] at $h:ident
        | rw [MProg.cas_bind] at $h:ident
        | rw [MProg.stxrOp_bind] at $h:ident
        | rw [MProg.stxr_bind] at $h:ident
        | rw [MProg.call_bind] at $h:ident
        | rw [MProg.doCall_bind] at $h:ident
        | rw [MProg.callIndirect_bind] at $h:ident
        | rw [MProg.doCallIndirect_bind] at $h:ident
        | rw [MProg.tailCall_bind] at $h:ident
        | rw [MProg.tailCallIndirect_bind] at $h:ident
        | rw [MProg.callNoRet_bind] at $h:ident))

/-! ## Pure Evaluator for Call-Free `MProg` & Region-Shape Preservation -/

/-- Purely functional interpreter for call-free `MProg` trees over read-only regions `ro` and
    read-write regions `rw`. Returns `none` on `.fail`, `.undef64`, or any call / tail-call effect. -/
@[expose] def evalMProgPure {α : Type} (ro : List ReadRegion) :
    MProg α → List RWRegion → Option (α × List RWRegion)
  | .ret a, rw => some (a, rw)
  | .fail, _ => none
  | .undef64 _, _ => none
  | .readMem addr w k, rw =>
      match readStateMem ro rw addr w with
      | some bs => evalMProgPure ro (k bs) rw
      | none => none
  | .readMem16 addr k, rw =>
      match readStateMem16 ro rw addr with
      | some bs => evalMProgPure ro (k bs) rw
      | none => none
  | .readMem32 addr k, rw =>
      match readStateMem32 ro rw addr with
      | some bs => evalMProgPure ro (k bs) rw
      | none => none
  | .readMemN addr len k, rw =>
      match readStateMemN ro rw addr len with
      | some bs => evalMProgPure ro (k bs) rw
      | none => none
  | .writeMem addr patch k, rw =>
      match writeRWRegions rw addr patch with
      | some rw' => evalMProgPure ro k rw'
      | none => none
  | .readAtomic addr w k, rw =>
      if w.isAligned addr then
        match readStateMem ro rw addr w with
        | some bs => evalMProgPure ro (k bs) rw
        | none => none
      else
        none
  | .writeAtomic addr w patch k, rw =>
      if w.isAligned addr && patch.length == w.bytes then
        match writeRWRegions rw addr patch with
        | some rw' => evalMProgPure ro k rw'
        | none => none
      else
        none
  | .atomicRmwOp op w addr val k, rw =>
      if w.isAligned addr then
        match readRWRegions rw addr w with
        | .hit oldBs =>
            match writeRWRegions rw addr (encodeAtomicRmwBytes op w oldBs (.i64 val)) with
            | some rw' => evalMProgPure ro (k oldBs) rw'
            | none => none
        | _ => none
      else
        none
  | .casOp w addr cmp newVal k, rw =>
      if w.isAligned addr then
        match readRWRegions rw addr w with
        | .hit oldBs =>
            match writeRWRegions rw addr (encodeCasBytes w oldBs (.i64 cmp) (.i64 newVal)) with
            | some rw' => evalMProgPure ro (k oldBs) rw'
            | none => none
        | _ => none
      else
        none
  | .stxrOp _ _ _ _, _ => none
  | .call _ _ _ _, _ => none
  | .callIndirect _ _ _ _, _ => none
  | .tailCall _ _, _ => none
  | .tailCallIndirect _ _, _ => none
  | .callNoRet _ _, _ => none

/-- `evalMProgPure` is a monad homomorphism from `MProg` into `Option` state-passing. -/
theorem evalMProgPure_bind {α β : Type} (ro : List ReadRegion) :
    ∀ (p : MProg α) (f : α → MProg β) (rw : List RWRegion),
      evalMProgPure ro (p.bind f) rw =
        (evalMProgPure ro p rw).bind (fun st => evalMProgPure ro (f st.1) st.2)
  | .ret _, _, _ => rfl
  | .fail, _, _ => rfl
  | .undef64 _, _, _ => rfl
  | .readMem addr w k, f, rw => by
      simp only [MProg.readMem_bind, evalMProgPure]
      cases readStateMem ro rw addr w with
      | none => rfl
      | some bs => exact evalMProgPure_bind ro (k bs) f rw
  | .readMem16 addr k, f, rw => by
      simp only [MProg.readMem16_bind, evalMProgPure]
      cases readStateMem16 ro rw addr with
      | none => rfl
      | some bs => exact evalMProgPure_bind ro (k bs) f rw
  | .readMem32 addr k, f, rw => by
      simp only [MProg.readMem32_bind, evalMProgPure]
      cases readStateMem32 ro rw addr with
      | none => rfl
      | some bs => exact evalMProgPure_bind ro (k bs) f rw
  | .readMemN addr len k, f, rw => by
      simp only [MProg.readMemN_bind, evalMProgPure]
      cases readStateMemN ro rw addr len with
      | none => rfl
      | some bs => exact evalMProgPure_bind ro (k bs) f rw
  | .writeMem addr patch k, f, rw => by
      simp only [MProg.writeMem_bind, evalMProgPure]
      cases writeRWRegions rw addr patch with
      | none => rfl
      | some rw' => exact evalMProgPure_bind ro k f rw'
  | .readAtomic addr w k, f, rw => by
      simp only [MProg.readAtomic_bind, evalMProgPure]
      cases w.isAligned addr with
      | false => rfl
      | true =>
          simp only [↓reduceIte]
          cases readStateMem ro rw addr w with
          | none => rfl
          | some bs => exact evalMProgPure_bind ro (k bs) f rw
  | .writeAtomic addr w patch k, f, rw => by
      simp only [MProg.writeAtomic_bind, evalMProgPure]
      cases (w.isAligned addr && patch.length == w.bytes) with
      | false => rfl
      | true =>
          simp only [↓reduceIte]
          cases writeRWRegions rw addr patch with
          | none => rfl
          | some rw' => exact evalMProgPure_bind ro k f rw'
  | .atomicRmwOp op w addr val k, f, rw => by
      simp only [MProg.atomicRmwOp_bind, evalMProgPure]
      cases w.isAligned addr with
      | false => rfl
      | true =>
          simp only [↓reduceIte]
          cases readRWRegions rw addr w with
          | uninit => rfl
          | miss => rfl
          | hit oldBs =>
              dsimp only
              cases writeRWRegions rw addr (encodeAtomicRmwBytes op w oldBs (.i64 val)) with
              | none => rfl
              | some rw' => exact evalMProgPure_bind ro (k oldBs) f rw'
  | .casOp w addr cmp newVal k, f, rw => by
      simp only [MProg.casOp_bind, evalMProgPure]
      cases w.isAligned addr with
      | false => rfl
      | true =>
          simp only [↓reduceIte]
          cases readRWRegions rw addr w with
          | uninit => rfl
          | miss => rfl
          | hit oldBs =>
              dsimp only
              cases writeRWRegions rw addr (encodeCasBytes w oldBs (.i64 cmp) (.i64 newVal)) with
              | none => rfl
              | some rw' => exact evalMProgPure_bind ro (k oldBs) f rw'
  | .stxrOp _ _ _ _, _, _ => rfl
  | .call _ _ _ _, _, _ => rfl
  | .callIndirect _ _ _ _, _, _ => rfl
  | .tailCall _ _, _, _ => rfl
  | .tailCallIndirect _ _, _, _ => rfl
  | .callNoRet _ _, _, _ => rfl

/-- Unfold `evalMProgPure` on a `do`-bound `MProg.load` (`do let bs ← MProg.load addr w; k bs`). -/
theorem evalMProgPure_load_do {α : Type} (ro : List ReadRegion)
    (addr : BitVec 64) (w : MemWidth) (k : List (BitVec 8) → MProg α)
    (rw : List RWRegion) :
    evalMProgPure ro (do let bs ← MProg.load addr w; k bs) rw =
      match readStateMem ro rw addr w with
      | some bs => evalMProgPure ro (k bs) rw
      | none => none := by
  simp only [MProg.bind_eq, MProg.load_bind, evalMProgPure]

/-- Unfold `evalMProgPure` on a `do`-bound `MProg.load16` (`do let bs ← MProg.load16 addr; k bs`). -/
theorem evalMProgPure_load16_do {α : Type} (ro : List ReadRegion)
    (addr : BitVec 64) (k : List (BitVec 8) → MProg α)
    (rw : List RWRegion) :
    evalMProgPure ro (do let bs ← MProg.load16 addr; k bs) rw =
      match readStateMem16 ro rw addr with
      | some bs => evalMProgPure ro (k bs) rw
      | none => none := by
  simp only [MProg.bind_eq, MProg.load16_bind, evalMProgPure]

/-- Unfold `evalMProgPure` on a `do`-bound `MProg.store` (`do MProg.store addr patch; k`). -/
theorem evalMProgPure_store_do {α : Type} (ro : List ReadRegion)
    (addr : BitVec 64) (patch : List (BitVec 8)) (k : MProg α)
    (rw : List RWRegion) :
    evalMProgPure ro (do MProg.store addr patch; k) rw =
      match writeRWRegions rw addr patch with
      | some rw' => evalMProgPure ro k rw'
      | none => none := by
  simp only [MProg.bind_eq, MProg.store_bind, evalMProgPure]

/-- Unfold `evalMProgPure` on a `do`-bound `MProg.load32` (`do let bs ← MProg.load32 addr; k bs`). -/
theorem evalMProgPure_load32_do {α : Type} (ro : List ReadRegion)
    (addr : BitVec 64) (k : List (BitVec 8) → MProg α)
    (rw : List RWRegion) :
    evalMProgPure ro (do let bs ← MProg.load32 addr; k bs) rw =
      match readStateMem32 ro rw addr with
      | some bs => evalMProgPure ro (k bs) rw
      | none => none := by
  simp only [MProg.bind_eq, MProg.load32_bind, evalMProgPure]

/-- `evalMProgPure` distributes over `Bind.bind` (`>>=` / `do`-notation). -/
theorem evalMProgPure_bind_do {α β : Type} (ro : List ReadRegion)
    (p : MProg α) (f : α → MProg β) (rw : List RWRegion) :
    evalMProgPure ro (p >>= f) rw =
      (evalMProgPure ro p rw).bind (fun st => evalMProgPure ro (f st.1) st.2) :=
  evalMProgPure_bind ro p f rw

/-- Unfold `evalMProgPure` on `(MProg.load addr w).bind k`. -/
theorem evalMProgPure_load_bind {α : Type} (ro : List ReadRegion)
    (addr : BitVec 64) (w : MemWidth) (k : List (BitVec 8) → MProg α)
    (rw : List RWRegion) :
    evalMProgPure ro ((MProg.load addr w).bind k) rw =
      match readStateMem ro rw addr w with
      | some bs => evalMProgPure ro (k bs) rw
      | none => none := by
  simp only [MProg.load_bind, evalMProgPure]

/-- Unfold `evalMProgPure` on `(MProg.load16 addr).bind k`. -/
theorem evalMProgPure_load16_bind {α : Type} (ro : List ReadRegion)
    (addr : BitVec 64) (k : List (BitVec 8) → MProg α)
    (rw : List RWRegion) :
    evalMProgPure ro ((MProg.load16 addr).bind k) rw =
      match readStateMem16 ro rw addr with
      | some bs => evalMProgPure ro (k bs) rw
      | none => none := by
  simp only [MProg.load16_bind, evalMProgPure]

/-- Unfold `evalMProgPure` on `(MProg.load32 addr).bind k`. -/
theorem evalMProgPure_load32_bind {α : Type} (ro : List ReadRegion)
    (addr : BitVec 64) (k : List (BitVec 8) → MProg α)
    (rw : List RWRegion) :
    evalMProgPure ro ((MProg.load32 addr).bind k) rw =
      match readStateMem32 ro rw addr with
      | some bs => evalMProgPure ro (k bs) rw
      | none => none := by
  simp only [MProg.load32_bind, evalMProgPure]

/-- Unfold `evalMProgPure` on `(MProg.store addr patch).bind k`. -/
theorem evalMProgPure_store_bind {α : Type} (ro : List ReadRegion)
    (addr : BitVec 64) (patch : List (BitVec 8)) (k : Unit → MProg α)
    (rw : List RWRegion) :
    evalMProgPure ro ((MProg.store addr patch).bind k) rw =
      match writeRWRegions rw addr patch with
      | some rw' => evalMProgPure ro (k ()) rw'
      | none => none := by
  simp only [MProg.store_bind, evalMProgPure]

/-- Unfold `evalMProgPure` on `MProg.store addr patch >>= k` with an arbitrary `Unit → MProg α` continuation. -/
theorem evalMProgPure_store_do_k {α : Type} (ro : List ReadRegion)
    (addr : BitVec 64) (patch : List (BitVec 8)) (k : Unit → MProg α)
    (rw : List RWRegion) :
    evalMProgPure ro (MProg.store addr patch >>= k) rw =
      match writeRWRegions rw addr patch with
      | some rw' => evalMProgPure ro (k ()) rw'
      | none => none := by
  simp only [MProg.bind_store, evalMProgPure]

private theorem readOptBytes_map_some_m : ∀ bs : List (BitVec 8), readOptBytes (bs.map some) = some bs
  | [] => rfl
  | _ :: rest => by simp [readOptBytes, readOptBytes_map_some_m rest]

/-- Single-region `[RWRegion.init base buf]` in-bounds hit reduction for `readRWRegions`. -/
theorem readRWRegions_singleton_init_hit (base addr : BitVec 64) (buf : List (BitVec 8))
    (w : MemWidth) (hlen : (addr - base).toNat + w.bytes ≤ buf.length) :
    readRWRegions [RWRegion.init base buf] addr w =
      .hit ((buf.drop (addr - base).toNat).take w.bytes) := by
  simp only [readRWRegions, RWRegion.init, List.length_map, hlen, decide_true, ↓reduceIte,
    readOptSlice, ← List.map_drop, ← List.map_take, readOptBytes_map_some_m]

/-- Single-region `[RWRegion.init base buf]` out-of-bounds miss reduction for `readRWRegions`. -/
theorem readRWRegions_singleton_init_miss (base addr : BitVec 64) (buf : List (BitVec 8))
    (w : MemWidth) (hmiss : ¬ ((addr - base).toNat + w.bytes ≤ buf.length)) :
    readRWRegions [RWRegion.init base buf] addr w = .miss := by
  simp only [readRWRegions, RWRegion.init, List.length_map, hmiss, decide_false,
    Bool.false_eq_true, ↓reduceIte]

/-- Single-region `[RWRegion.init base buf]` 16-byte in-bounds hit reduction for `readRWRegions16`. -/
theorem readRWRegions16_singleton_init_hit (base addr : BitVec 64) (buf : List (BitVec 8))
    (hlen : (addr - base).toNat + 16 ≤ buf.length) :
    readRWRegions16 [RWRegion.init base buf] addr =
      .hit ((buf.drop (addr - base).toNat).take 16) := by
  simp only [readRWRegions16, RWRegion.init, List.length_map, hlen, decide_true, ↓reduceIte,
    readOptSlice, ← List.map_drop, ← List.map_take, readOptBytes_map_some_m]

/-- Single-region `[RWRegion.init base buf]` 16-byte out-of-bounds miss reduction for `readRWRegions16`. -/
theorem readRWRegions16_singleton_init_miss (base addr : BitVec 64) (buf : List (BitVec 8))
    (hmiss : ¬ ((addr - base).toNat + 16 ≤ buf.length)) :
    readRWRegions16 [RWRegion.init base buf] addr = .miss := by
  simp only [readRWRegions16, RWRegion.init, List.length_map, hmiss, decide_false,
    Bool.false_eq_true, ↓reduceIte]

/-- Single-region `[RWRegion.init base buf]` in-bounds update reduction for `writeRWRegions`. -/
theorem writeRWRegions_singleton_init (base addr : BitVec 64)
    (buf patch : List (BitVec 8))
    (hlen : (addr - base).toNat + patch.length ≤ buf.length) :
    writeRWRegions [RWRegion.init base buf] addr patch =
      some [RWRegion.init base
        (buf.take (addr - base).toNat ++ patch ++
          buf.drop ((addr - base).toNat + patch.length))] := by
  simp only [writeRWRegions, RWRegion.init, List.length_map, hlen, decide_true, ↓reduceIte,
    writeOptSlice, List.map_append, List.map_take, List.map_drop]

/-- Step `evalMProgPure` on a `do`-bound `MProg.load` hitting a single initialized RW buffer. -/
theorem evalMProgPure_load_do_rw_singleton {α : Type} (ro : List ReadRegion)
    (base addr : BitVec 64) (buf : List (BitVec 8)) (w : MemWidth)
    (k : List (BitVec 8) → MProg α)
    (hlen : (addr - base).toNat + w.bytes ≤ buf.length) :
    evalMProgPure ro (do let bs ← MProg.load addr w; k bs) [RWRegion.init base buf] =
      evalMProgPure ro (k ((buf.drop (addr - base).toNat).take w.bytes))
        [RWRegion.init base buf] := by
  rw [evalMProgPure_load_do]
  simp only [readStateMem, readRWRegions_singleton_init_hit base addr buf w hlen]

/-- Step `evalMProgPure` on a `do`-bound `MProg.load16` hitting a single initialized RW buffer. -/
theorem evalMProgPure_load16_do_rw_singleton {α : Type} (ro : List ReadRegion)
    (base addr : BitVec 64) (buf : List (BitVec 8))
    (k : List (BitVec 8) → MProg α)
    (hlen : (addr - base).toNat + 16 ≤ buf.length) :
    evalMProgPure ro (do let bs ← MProg.load16 addr; k bs) [RWRegion.init base buf] =
      evalMProgPure ro (k ((buf.drop (addr - base).toNat).take 16))
        [RWRegion.init base buf] := by
  rw [evalMProgPure_load16_do]
  simp only [readStateMem16, readRWRegions16_singleton_init_hit base addr buf hlen]

/-- Step `evalMProgPure` on a `do`-bound `MProg.load` given a `readStateMem` witness. -/
theorem evalMProgPure_load_do_ro {α : Type} (ro : List ReadRegion) (rw : List RWRegion)
    (addr : BitVec 64) (w : MemWidth) (bs : List (BitVec 8))
    (k : List (BitVec 8) → MProg α)
    (hread : readStateMem ro rw addr w = some bs) :
    evalMProgPure ro (do let r ← MProg.load addr w; k r) rw =
      evalMProgPure ro (k bs) rw := by
  rw [evalMProgPure_load_do, hread]

/-- Step `evalMProgPure` on a `do`-bound `MProg.load16` given a `readStateMem16` witness. -/
theorem evalMProgPure_load16_do_ro {α : Type} (ro : List ReadRegion) (rw : List RWRegion)
    (addr : BitVec 64) (bs : List (BitVec 8))
    (k : List (BitVec 8) → MProg α)
    (hread : readStateMem16 ro rw addr = some bs) :
    evalMProgPure ro (do let r ← MProg.load16 addr; k r) rw =
      evalMProgPure ro (k bs) rw := by
  rw [evalMProgPure_load16_do, hread]

/-- Step `evalMProgPure` on a `do`-bound `MProg.load16` falling through `rw` into `ro`. -/
theorem evalMProgPure_load16_do_ro_of_miss {α : Type} (ro : List ReadRegion)
    (rw : List RWRegion) (addr : BitVec 64) (bs : List (BitVec 8))
    (k : List (BitVec 8) → MProg α)
    (hmiss : readRWRegions16 rw addr = .miss)
    (hro : readMemRegions16 ro addr = some bs) :
    evalMProgPure ro (do let r ← MProg.load16 addr; k r) rw =
      evalMProgPure ro (k bs) rw := by
  rw [evalMProgPure_load16_do]
  simp only [readStateMem16, hmiss, hro]

/-- Step `evalMProgPure` on a `do`-bound `MProg.load16` missing a single RW buffer and hitting `ro`. -/
theorem evalMProgPure_load16_do_ro_singleton_rw {α : Type} (ro : List ReadRegion)
    (base addr : BitVec 64) (buf bs : List (BitVec 8))
    (k : List (BitVec 8) → MProg α)
    (hmiss : ¬ ((addr - base).toNat + 16 ≤ buf.length))
    (hro : readMemRegions16 ro addr = some bs) :
    evalMProgPure ro (do let r ← MProg.load16 addr; k r) [RWRegion.init base buf] =
      evalMProgPure ro (k bs) [RWRegion.init base buf] :=
  evalMProgPure_load16_do_ro_of_miss ro [RWRegion.init base buf] addr bs k
    (readRWRegions16_singleton_init_miss base addr buf hmiss) hro

/-- Step `evalMProgPure` on a `do`-bound `MProg.store` updating a single initialized RW buffer. -/
theorem evalMProgPure_store_do_rw_singleton {α : Type} (ro : List ReadRegion)
    (base addr : BitVec 64) (buf patch : List (BitVec 8)) (k : MProg α)
    (hlen : (addr - base).toNat + patch.length ≤ buf.length) :
    evalMProgPure ro (do MProg.store addr patch; k) [RWRegion.init base buf] =
      evalMProgPure ro k [RWRegion.init base
        (buf.take (addr - base).toNat ++ patch ++
          buf.drop ((addr - base).toNat + patch.length))] := by
  rw [evalMProgPure_store_do, writeRWRegions_singleton_init base addr buf patch hlen]

/-- Single-region `[RWRegion.init base buf]` 32-byte in-bounds hit reduction for `readRWRegions32`. -/
theorem readRWRegions32_singleton_init_hit (base addr : BitVec 64) (buf : List (BitVec 8))
    (hlen : (addr - base).toNat + 32 ≤ buf.length) :
    readRWRegions32 [RWRegion.init base buf] addr =
      .hit ((buf.drop (addr - base).toNat).take 32) := by
  simp only [readRWRegions32, RWRegion.init, List.length_map, hlen, decide_true, ↓reduceIte,
    readOptSlice, ← List.map_drop, ← List.map_take, readOptBytes_map_some_m]

/-- Single-region `[RWRegion.init base buf]` 32-byte out-of-bounds miss reduction for `readRWRegions32`. -/
theorem readRWRegions32_singleton_init_miss (base addr : BitVec 64) (buf : List (BitVec 8))
    (hmiss : ¬ ((addr - base).toNat + 32 ≤ buf.length)) :
    readRWRegions32 [RWRegion.init base buf] addr = .miss := by
  simp only [readRWRegions32, RWRegion.init, List.length_map, hmiss, decide_false,
    Bool.false_eq_true, ↓reduceIte]

/-- Step `evalMProgPure` on a `do`-bound `MProg.load32` hitting a single initialized RW buffer. -/
theorem evalMProgPure_load32_do_rw_singleton {α : Type} (ro : List ReadRegion)
    (base addr : BitVec 64) (buf : List (BitVec 8))
    (k : List (BitVec 8) → MProg α)
    (hlen : (addr - base).toNat + 32 ≤ buf.length) :
    evalMProgPure ro (do let bs ← MProg.load32 addr; k bs) [RWRegion.init base buf] =
      evalMProgPure ro (k ((buf.drop (addr - base).toNat).take 32))
        [RWRegion.init base buf] := by
  rw [evalMProgPure_load32_do]
  simp only [readStateMem32, readRWRegions32_singleton_init_hit base addr buf hlen]

/-- Step `evalMProgPure` on a `do`-bound `MProg.load32` given a `readStateMem32` witness. -/
theorem evalMProgPure_load32_do_ro {α : Type} (ro : List ReadRegion) (rw : List RWRegion)
    (addr : BitVec 64) (bs : List (BitVec 8))
    (k : List (BitVec 8) → MProg α)
    (hread : readStateMem32 ro rw addr = some bs) :
    evalMProgPure ro (do let r ← MProg.load32 addr; k r) rw =
      evalMProgPure ro (k bs) rw := by
  rw [evalMProgPure_load32_do, hread]

/-- Step `evalMProgPure` on a `do`-bound `MProg.load32` falling through `rw` into `ro`. -/
theorem evalMProgPure_load32_do_ro_of_miss {α : Type} (ro : List ReadRegion)
    (rw : List RWRegion) (addr : BitVec 64) (bs : List (BitVec 8))
    (k : List (BitVec 8) → MProg α)
    (hmiss : readRWRegions32 rw addr = .miss)
    (hro : readMemRegions32 ro addr = some bs) :
    evalMProgPure ro (do let r ← MProg.load32 addr; k r) rw =
      evalMProgPure ro (k bs) rw := by
  rw [evalMProgPure_load32_do]
  simp only [readStateMem32, hmiss, hro]

/-- Step `evalMProgPure` on a `do`-bound `MProg.load32` missing a single RW buffer and hitting `ro`. -/
theorem evalMProgPure_load32_do_ro_singleton_rw {α : Type} (ro : List ReadRegion)
    (base addr : BitVec 64) (buf bs : List (BitVec 8))
    (k : List (BitVec 8) → MProg α)
    (hmiss : ¬ ((addr - base).toNat + 32 ≤ buf.length))
    (hro : readMemRegions32 ro addr = some bs) :
    evalMProgPure ro (do let r ← MProg.load32 addr; k r) [RWRegion.init base buf] =
      evalMProgPure ro (k bs) [RWRegion.init base buf] :=
  evalMProgPure_load32_do_ro_of_miss ro [RWRegion.init base buf] addr bs k
    (readRWRegions32_singleton_init_miss base addr buf hmiss) hro

/-- Shape of an `RWRegion` list: `(base, byteLength)` of each region. -/
@[expose] def rwRegionShapes (rw : List RWRegion) : List (BitVec 64 × Nat) :=
  rw.map fun r => (r.1, r.2.length)

/-- Every successful `writeRWRegions` preserves the base address and byte length of every region. -/
theorem writeRWRegions_preserves_shape {rw rw' : List RWRegion} {addr : BitVec 64}
    {patch : List (BitVec 8)}
    (h : writeRWRegions rw addr patch = some rw') :
    rwRegionShapes rw' = rwRegionShapes rw := by
  induction rw generalizing rw' with
  | nil => simp [writeRWRegions] at h
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      simp only [writeRWRegions] at h
      split at h
      · rename_i hle
        have hle' : (addr - base).toNat + patch.length ≤ obs.length := of_decide_eq_true hle
        injection h with hrw'
        subst hrw'
        have hlen : (writeOptSlice obs (addr - base).toNat (patch.map some)).length = obs.length := by
          apply writeOptSlice_length
          simpa [List.length_map] using hle'
        simp only [rwRegionShapes, List.map_cons]
        exact congrArg (· :: _) (congrArg (base, ·) hlen)
      · cases hw : writeRWRegions rest addr patch with
        | none => simp [hw] at h
        | some rest' =>
            simp only [hw, Option.map_some, Option.some.injEq] at h
            subst h
            have hrest := ih hw
            simp only [rwRegionShapes, List.map_cons] at hrest ⊢
            exact congrArg ((base, obs.length) :: ·) hrest

/-- Every successful `evalMProgPure` run preserves the base address and byte length of every region. -/
theorem evalMProgPure_preserves_shape {α : Type} {ro : List ReadRegion}
    {p : MProg α} {rw rw' : List RWRegion} {a : α}
    (h : evalMProgPure ro p rw = some (a, rw')) :
    rwRegionShapes rw' = rwRegionShapes rw := by
  induction p generalizing rw with
  | ret _ =>
      simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at h
      rw [h.2]
  | fail => simp [evalMProgPure] at h
  | undef64 _ _ => simp [evalMProgPure] at h
  | readMem addr w k ih =>
      simp only [evalMProgPure] at h
      cases hr : readStateMem ro rw addr w with
      | none => simp [hr] at h
      | some bs =>
          simp only [hr] at h
          exact ih bs h
  | readMem16 addr k ih =>
      simp only [evalMProgPure] at h
      cases hr : readStateMem16 ro rw addr with
      | none => simp [hr] at h
      | some bs =>
          simp only [hr] at h
          exact ih bs h
  | readMem32 addr k ih =>
      simp only [evalMProgPure] at h
      cases hr : readStateMem32 ro rw addr with
      | none => simp [hr] at h
      | some bs =>
          simp only [hr] at h
          exact ih bs h
  | readMemN addr len k ih =>
      simp only [evalMProgPure] at h
      cases hr : readStateMemN ro rw addr len with
      | none => simp [hr] at h
      | some bs =>
          simp only [hr] at h
          exact ih bs h
  | writeMem addr patch k ih =>
      simp only [evalMProgPure] at h
      cases hw : writeRWRegions rw addr patch with
      | none => simp [hw] at h
      | some rw1 =>
          simp only [hw] at h
          exact (ih h).trans (writeRWRegions_preserves_shape hw)
  | readAtomic addr w k ih =>
      simp only [evalMProgPure] at h
      cases hal : w.isAligned addr with
      | false => simp [hal] at h
      | true =>
          simp only [hal, ↓reduceIte] at h
          cases hr : readStateMem ro rw addr w with
          | none => simp [hr] at h
          | some bs =>
              simp only [hr] at h
              exact ih bs h
  | writeAtomic addr w patch k ih =>
      simp only [evalMProgPure] at h
      cases hcond : (w.isAligned addr && patch.length == w.bytes) with
      | false => simp [hcond] at h
      | true =>
          simp only [hcond, ↓reduceIte] at h
          cases hw : writeRWRegions rw addr patch with
          | none => simp [hw] at h
          | some rw1 =>
              simp only [hw] at h
              exact (ih h).trans (writeRWRegions_preserves_shape hw)
  | atomicRmwOp op w addr val k ih =>
      simp only [evalMProgPure] at h
      cases hal : w.isAligned addr with
      | false => simp [hal] at h
      | true =>
          simp only [hal, ↓reduceIte] at h
          cases hr : readRWRegions rw addr w with
          | uninit => simp [hr] at h
          | miss => simp [hr] at h
          | hit oldBs =>
              simp only [hr] at h
              cases hw : writeRWRegions rw addr (encodeAtomicRmwBytes op w oldBs (.i64 val)) with
              | none => simp [hw] at h
              | some rw1 =>
                  simp only [hw] at h
                  exact (ih oldBs h).trans (writeRWRegions_preserves_shape hw)
  | casOp w addr cmp newVal k ih =>
      simp only [evalMProgPure] at h
      cases hal : w.isAligned addr with
      | false => simp [hal] at h
      | true =>
          simp only [hal, ↓reduceIte] at h
          cases hr : readRWRegions rw addr w with
          | uninit => simp [hr] at h
          | miss => simp [hr] at h
          | hit oldBs =>
              simp only [hr] at h
              cases hw : writeRWRegions rw addr (encodeCasBytes w oldBs (.i64 cmp) (.i64 newVal)) with
              | none => simp [hw] at h
              | some rw1 =>
                  simp only [hw] at h
                  exact (ih oldBs h).trans (writeRWRegions_preserves_shape hw)
  | stxrOp _ _ _ _ _ => simp [evalMProgPure] at h
  | call _ _ _ _ => simp [evalMProgPure] at h
  | callIndirect _ _ _ _ => simp [evalMProgPure] at h
  | tailCall _ _ => simp [evalMProgPure] at h
  | tailCallIndirect _ _ => simp [evalMProgPure] at h
  | callNoRet _ _ => simp [evalMProgPure] at h

/-! ## Scoped Stack `alloca` Regions -/

/-- Convert a list of escaped stack `alloca` sizes starting at slot `idx` into uninitialized
    `RWRegion`s backed by `ab idx, ab (idx + 1), ...`. -/
@[expose] def allocasToRWRegions (ab : AllocaId → BitVec 64) : List Nat → Nat → List RWRegion
  | [], _ => []
  | sz :: rest, idx => RWRegion.uninit (ab idx) sz :: allocasToRWRegions ab rest (idx + 1)

@[simp] theorem allocasToRWRegions_length (ab : AllocaId → BitVec 64) :
    ∀ (allocas : List Nat) (idx : Nat),
      (allocasToRWRegions ab allocas idx).length = allocas.length
  | [], _ => rfl
  | _ :: rest, idx => congrArg Nat.succ (allocasToRWRegions_length ab rest (idx + 1))

/-- Predicate asserting that the first `allocas.length` entries of `rw` have bases
    `ab idx, ab (idx + 1), ...` and byte lengths matching `allocas`. -/
@[expose] def AllocaRegionsMatchFrom (ab : AllocaId → BitVec 64) :
    List Nat → Nat → List RWRegion → Prop
  | [], _, _ => True
  | sz :: rest, idx, (base, obs) :: rwRest =>
      base = ab idx ∧ obs.length = sz ∧ AllocaRegionsMatchFrom ab rest (idx + 1) rwRest
  | _ :: _, _, [] => False

/-- Predicate asserting that the first `allocas.length` regions of `rw` match `fn.allocas` at
    base addresses `ab 0, ab 1, ...` and matching byte lengths. -/
@[expose] def AllocaRegionsMatch (ab : AllocaId → BitVec 64) (allocas : List Nat)
    (rw : List RWRegion) : Prop :=
  AllocaRegionsMatchFrom ab allocas 0 rw

theorem AllocaRegionsMatchFrom_allocasToRWRegions (ab : AllocaId → BitVec 64)
    (tail : List RWRegion) :
    ∀ (allocas : List Nat) (idx : Nat),
      AllocaRegionsMatchFrom ab allocas idx (allocasToRWRegions ab allocas idx ++ tail)
  | [], _ => trivial
  | _ :: rest, idx =>
      ⟨rfl, List.length_replicate,
       AllocaRegionsMatchFrom_allocasToRWRegions ab tail rest (idx + 1)⟩

theorem AllocaRegionsMatch_allocasToRWRegions (ab : AllocaId → BitVec 64)
    (allocas : List Nat) (tail : List RWRegion) :
    AllocaRegionsMatch ab allocas (allocasToRWRegions ab allocas 0 ++ tail) :=
  AllocaRegionsMatchFrom_allocasToRWRegions ab tail allocas 0

/-- `AllocaRegionsMatchFrom` depends only on `rwRegionShapes`. -/
theorem AllocaRegionsMatchFrom_of_shapes {ab : AllocaId → BitVec 64} :
    ∀ {allocas : List Nat} {idx : Nat} {rw1 rw2 : List RWRegion},
      rwRegionShapes rw2 = rwRegionShapes rw1 →
      AllocaRegionsMatchFrom ab allocas idx rw1 →
      AllocaRegionsMatchFrom ab allocas idx rw2
  | [], _, _, _, _, _ => trivial
  | _ :: _, _, [], _, _, h => False.elim h
  | _ :: _, _, _ :: _, [], hsh, _ => by simp [rwRegionShapes] at hsh
  | _ :: rest, idx, (b1, o1) :: r1, (b2, o2) :: r2, hsh, ⟨hb, hl, hrest⟩ => by
      simp only [rwRegionShapes, List.map_cons, List.cons.injEq, Prod.mk.injEq] at hsh
      exact ⟨hsh.1.1.trans hb, hsh.1.2.trans hl,
        AllocaRegionsMatchFrom_of_shapes hsh.2 hrest⟩

theorem AllocaRegionsMatch_of_shapes {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {rw1 rw2 : List RWRegion}
    (hsh : rwRegionShapes rw2 = rwRegionShapes rw1)
    (hm : AllocaRegionsMatch ab allocas rw1) :
    AllocaRegionsMatch ab allocas rw2 :=
  AllocaRegionsMatchFrom_of_shapes hsh hm

/-- Every successful `writeRWRegions` preserves `AllocaRegionsMatch`. -/
theorem AllocaRegionsMatch_writeRWRegions {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {rw rw' : List RWRegion} {addr : BitVec 64} {patch : List (BitVec 8)}
    (hm : AllocaRegionsMatch ab allocas rw)
    (hw : writeRWRegions rw addr patch = some rw') :
    AllocaRegionsMatch ab allocas rw' :=
  AllocaRegionsMatch_of_shapes (writeRWRegions_preserves_shape hw) hm

/-- Every successful `evalMProgPure` run preserves `AllocaRegionsMatch`. -/
theorem AllocaRegionsMatch_evalMProgPure {α : Type} {ab : AllocaId → BitVec 64}
    {allocas : List Nat} {ro : List ReadRegion} {p : MProg α}
    {rw rw' : List RWRegion} {a : α}
    (hm : AllocaRegionsMatch ab allocas rw)
    (heval : evalMProgPure ro p rw = some (a, rw')) :
    AllocaRegionsMatch ab allocas rw' :=
  AllocaRegionsMatch_of_shapes (evalMProgPure_preserves_shape heval) hm

/-! ## Generalized Monadic `LowIR` Evaluator -/

/-- Effect-polymorphic straight-line evaluator for `LowIR` operations into `MProg`.
    Supports all `.pure` ops (including `.allocaAddr`), `.undef64`, `.load`, `.loadPair64`,
    `.loadD`, `.loadQ`, `.store`, `.storePair64`, `.storeD`, `.storeQ`, `.call`, and
    `.callIndirect`. -/
@[expose] def evalMonadicOps (symAddr : SymId → BitVec 64) (allocaBase : AllocaId → BitVec 64) :
    List Op → List Val → MProg (List Val)
  | [], env => .ret env
  | .pure op args :: rest, env =>
      let v := evalPureOp symAddr allocaBase op (envGetList env args)
      evalMonadicOps symAddr allocaBase rest (v :: env)
  | .undef64 :: rest, env =>
      .undef64 fun v => evalMonadicOps symAddr allocaBase rest (.i64 v :: env)
  | .load w signed out64 addrIdx :: rest, env =>
      .readMem (envGet env addrIdx).as64 w fun bs =>
        evalMonadicOps symAddr allocaBase rest (decodeLoadVal w signed out64 bs :: env)
  | .loadPair64 addrIdx :: rest, env =>
      .readMem16 (envGet env addrIdx).as64 fun bs =>
        evalMonadicOps symAddr allocaBase rest
          (.i64 (Arm64.word64OfBytesLE (bs.drop 8) 0) ::
           .i64 (Arm64.word64OfBytesLE (bs.take 8) 0) :: env)
  | .loadD addrIdx :: rest, env =>
      .readMem (envGet env addrIdx).as64 .X64 fun bs =>
        evalMonadicOps symAddr allocaBase rest
          (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env)
  | .loadQ addrIdx :: rest, env =>
      .readMem16 (envGet env addrIdx).as64 fun bs =>
        evalMonadicOps symAddr allocaBase rest
          (.v128 (Arm64.word128OfBytesLE bs 0) :: env)
  | .loadPairQ addrIdx :: rest, env =>
      .readMem32 (envGet env addrIdx).as64 fun bs =>
        evalMonadicOps symAddr allocaBase rest
          (.v128 (Arm64.word128OfBytesLE (bs.drop 16) 0) ::
           .v128 (Arm64.word128OfBytesLE (bs.take 16) 0) :: env)
  | .loadVecN q n addrIdx :: rest, env =>
      .readMemN (envGet env addrIdx).as64 (n * (if q then 16 else 8)) fun bs =>
        evalMonadicOps symAddr allocaBase rest ((decodeVecN q n bs).reverse ++ env)
  | .store w addrIdx valIdx :: rest, env =>
      .writeMem (envGet env addrIdx).as64 (encodeStoreVal w (envGet env valIdx))
        (evalMonadicOps symAddr allocaBase rest env)
  | .storePair64 addrIdx val1Idx val2Idx :: rest, env =>
      .writeMem (envGet env addrIdx).as64
        (Arm64.leBytes64 (envGet env val1Idx).as64 ++ Arm64.leBytes64 (envGet env val2Idx).as64)
        (evalMonadicOps symAddr allocaBase rest env)
  | .storeD addrIdx valIdx :: rest, env =>
      .writeMem (envGet env addrIdx).as64
        (Arm64.leBytes64 ((envGet env valIdx).as128.truncate 64))
        (evalMonadicOps symAddr allocaBase rest env)
  | .storeQ addrIdx valIdx :: rest, env =>
      .writeMem (envGet env addrIdx).as64
        (Arm64.leBytes128 (envGet env valIdx).as128)
        (evalMonadicOps symAddr allocaBase rest env)
  | .storePairQ addrIdx val1Idx val2Idx :: rest, env =>
      .writeMem (envGet env addrIdx).as64
        (Arm64.leBytes128 (envGet env val1Idx).as128 ++ Arm64.leBytes128 (envGet env val2Idx).as128)
        (evalMonadicOps symAddr allocaBase rest env)
  | .storeVecN q addrIdx valIdxs :: rest, env =>
      .writeMem (envGet env addrIdx).as64
        (encodeVecN q (envGetList env valIdxs))
        (evalMonadicOps symAddr allocaBase rest env)
  | .loadAtomic w out64 addrIdx :: rest, env =>
      .readAtomic (envGet env addrIdx).as64 w fun bs =>
        evalMonadicOps symAddr allocaBase rest (decodeLoadVal w false out64 bs :: env)
  | .storeAtomic w addrIdx valIdx :: rest, env =>
      .writeAtomic (envGet env addrIdx).as64 w (encodeStoreVal w (envGet env valIdx))
        (evalMonadicOps symAddr allocaBase rest env)
  | .atomicRmw op w out64 addrIdx valIdx :: rest, env =>
      .atomicRmwOp op w (envGet env addrIdx).as64 (envGet env valIdx).as64 fun bs =>
        evalMonadicOps symAddr allocaBase rest (decodeLoadVal w false out64 bs :: env)
  | .cas w out64 addrIdx cmpIdx newValIdx :: rest, env =>
      .casOp w (envGet env addrIdx).as64 (envGet env cmpIdx).as64 (envGet env newValIdx).as64
        fun bs =>
          evalMonadicOps symAddr allocaBase rest (decodeLoadVal w false out64 bs :: env)
  | .stxr w addrIdx valIdx :: rest, env =>
      .stxrOp w (envGet env addrIdx).as64 (encodeStoreVal w (envGet env valIdx)) fun status =>
        evalMonadicOps symAddr allocaBase rest (.i32 status :: env)
  | .call sym argIdxs retCount :: rest, env =>
      .call sym (envGetList env argIdxs) retCount fun retVals =>
        evalMonadicOps symAddr allocaBase rest (retVals.reverse ++ env)
  | .callIndirect targetIdx argIdxs retCount :: rest, env =>
      .callIndirect (envGet env targetIdx).as64 (envGetList env argIdxs) retCount fun retVals =>
        evalMonadicOps symAddr allocaBase rest (retVals.reverse ++ env)

/-- Fuel-indexed monadic evaluator for a complete `LowIR` CFG into `MProg (List Val)`.
    Supports `.ret`, `.jump`, `.condBr`, `.switch`, `.tailCall`, `.tailCallIndirect`,
    `.callNoRet`, and `.unreachable` (mapped to `.fail`). -/
@[expose] def evalMonadicFuel (fn : IRFn) (symAddr : SymId → BitVec 64)
    (allocaBase : AllocaId → BitVec 64) : Nat → BlockId → List Val → MProg (List Val)
  | 0, _, _ => .fail
  | fuel + 1, bid, args =>
      match fn.blocks[bid]? with
      | none => .fail
      | some blk =>
          (evalMonadicOps symAddr allocaBase blk.ops args.reverse).bind fun env =>
            match blk.term with
            | .ret vs => .ret (envGetList env vs)
            | .jump tgt jargs =>
                evalMonadicFuel fn symAddr allocaBase fuel tgt (envGetList env jargs)
            | .condBr c tTgt tArgs fTgt fArgs =>
                if evalCond env c then
                  evalMonadicFuel fn symAddr allocaBase fuel tTgt (envGetList env tArgs)
                else
                  evalMonadicFuel fn symAddr allocaBase fuel fTgt (envGetList env fArgs)
            | .switch scrut cases =>
                match lookupSwitch (envGet env scrut).as64 cases with
                | some (tgt, jargs) =>
                    evalMonadicFuel fn symAddr allocaBase fuel tgt (envGetList env jargs)
                | none => .fail
            | .tailCall sym argIdxs => .tailCall sym (envGetList env argIdxs)
            | .tailCallIndirect tgt argIdxs =>
                .tailCallIndirect (envGet env tgt).as64 (envGetList env argIdxs)
            | .callNoRet sym argIdxs => .callNoRet sym (envGetList env argIdxs)
            | .unreachable => .fail

/-- One-step unfolding equation for `evalMonadicFuel`. -/
theorem evalMonadicFuel_succ (fn : IRFn) (symAddr : SymId → BitVec 64)
    (allocaBase : AllocaId → BitVec 64) (fuel : Nat) (bid : BlockId) (args : List Val) :
    evalMonadicFuel fn symAddr allocaBase (fuel + 1) bid args =
      match fn.blocks[bid]? with
      | none => .fail
      | some blk =>
          (evalMonadicOps symAddr allocaBase blk.ops args.reverse).bind fun env =>
            match blk.term with
            | .ret vs => .ret (envGetList env vs)
            | .jump tgt jargs =>
                evalMonadicFuel fn symAddr allocaBase fuel tgt (envGetList env jargs)
            | .condBr c tTgt tArgs fTgt fArgs =>
                if evalCond env c then
                  evalMonadicFuel fn symAddr allocaBase fuel tTgt (envGetList env tArgs)
                else
                  evalMonadicFuel fn symAddr allocaBase fuel fTgt (envGetList env fArgs)
            | .switch scrut cases =>
                match lookupSwitch (envGet env scrut).as64 cases with
                | some (tgt, jargs) =>
                    evalMonadicFuel fn symAddr allocaBase fuel tgt (envGetList env jargs)
                | none => .fail
            | .tailCall sym argIdxs => .tailCall sym (envGetList env argIdxs)
            | .tailCallIndirect tgt argIdxs =>
                .tailCallIndirect (envGet env tgt).as64 (envGetList env argIdxs)
            | .callNoRet sym argIdxs => .callNoRet sym (envGetList env argIdxs)
            | .unreachable => .fail := rfl

/-- One-step unfolding of `evalMonadicFuel` at a concrete `BasicBlock` without unfolding `fn`. -/
theorem evalMonadicFuel_succ_blk {fn : IRFn} {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {fuel : Nat} {bid : BlockId} {args : List Val}
    {blk : BasicBlock} (hblk : fn.blocks[bid]? = some blk) :
    evalMonadicFuel fn symAddr allocaBase (fuel + 1) bid args =
      (evalMonadicOps symAddr allocaBase blk.ops args.reverse).bind fun env =>
        match blk.term with
        | .ret vs => .ret (envGetList env vs)
        | .jump tgt jargs =>
            evalMonadicFuel fn symAddr allocaBase fuel tgt (envGetList env jargs)
        | .condBr c tTgt tArgs fTgt fArgs =>
            if evalCond env c then
              evalMonadicFuel fn symAddr allocaBase fuel tTgt (envGetList env tArgs)
            else
              evalMonadicFuel fn symAddr allocaBase fuel fTgt (envGetList env fArgs)
        | .switch scrut cases =>
            match lookupSwitch (envGet env scrut).as64 cases with
            | some (tgt, jargs) =>
                evalMonadicFuel fn symAddr allocaBase fuel tgt (envGetList env jargs)
            | none => .fail
        | .tailCall sym argIdxs => .tailCall sym (envGetList env argIdxs)
        | .tailCallIndirect tgt argIdxs =>
            .tailCallIndirect (envGet env tgt).as64 (envGetList env argIdxs)
        | .callNoRet sym argIdxs => .callNoRet sym (envGetList env argIdxs)
        | .unreachable => .fail := by
  rw [evalMonadicFuel_succ, hblk]

/-! ### Step Equations for `evalMonadicOps` -/

theorem evalMonadicOps_nil {symAddr : SymId → BitVec 64} {allocaBase : AllocaId → BitVec 64}
    {env : List Val} :
    evalMonadicOps symAddr allocaBase [] env = .ret env := rfl

theorem evalMonadicOps_pure_step {symAddr : SymId → BitVec 64} {allocaBase : AllocaId → BitVec 64}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.pure op args :: rest) env =
      evalMonadicOps symAddr allocaBase rest
        (evalPureOp symAddr allocaBase op (envGetList env args) :: env) := rfl

theorem evalMonadicOps_undef64_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.undef64 :: rest) env =
      .undef64 fun v => evalMonadicOps symAddr allocaBase rest (.i64 v :: env) := rfl

theorem evalMonadicOps_load_step {symAddr : SymId → BitVec 64} {allocaBase : AllocaId → BitVec 64}
    {w : MemWidth} {signed out64 : Bool} {addrIdx : Nat} {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.load w signed out64 addrIdx :: rest) env =
      .readMem (envGet env addrIdx).as64 w fun bs =>
        evalMonadicOps symAddr allocaBase rest (decodeLoadVal w signed out64 bs :: env) := rfl

theorem evalMonadicOps_loadPair64_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {addrIdx : Nat} {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.loadPair64 addrIdx :: rest) env =
      .readMem16 (envGet env addrIdx).as64 fun bs =>
        evalMonadicOps symAddr allocaBase rest
          (.i64 (Arm64.word64OfBytesLE (bs.drop 8) 0) ::
           .i64 (Arm64.word64OfBytesLE (bs.take 8) 0) :: env) := rfl

theorem evalMonadicOps_loadD_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {addrIdx : Nat} {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.loadD addrIdx :: rest) env =
      .readMem (envGet env addrIdx).as64 .X64 fun bs =>
        evalMonadicOps symAddr allocaBase rest
          (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env) := rfl

theorem evalMonadicOps_loadQ_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {addrIdx : Nat} {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.loadQ addrIdx :: rest) env =
      .readMem16 (envGet env addrIdx).as64 fun bs =>
        evalMonadicOps symAddr allocaBase rest
          (.v128 (Arm64.word128OfBytesLE bs 0) :: env) := rfl

theorem evalMonadicOps_loadPairQ_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {addrIdx : Nat} {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.loadPairQ addrIdx :: rest) env =
      .readMem32 (envGet env addrIdx).as64 fun bs =>
        evalMonadicOps symAddr allocaBase rest
          (.v128 (Arm64.word128OfBytesLE (bs.drop 16) 0) ::
           .v128 (Arm64.word128OfBytesLE (bs.take 16) 0) :: env) := rfl

theorem evalMonadicOps_loadVecN_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {q : Bool} {n addrIdx : Nat}
    {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.loadVecN q n addrIdx :: rest) env =
      .readMemN (envGet env addrIdx).as64 (n * (if q then 16 else 8)) fun bs =>
        evalMonadicOps symAddr allocaBase rest ((decodeVecN q n bs).reverse ++ env) := rfl

theorem evalMonadicOps_store_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {w : MemWidth} {addrIdx valIdx : Nat}
    {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.store w addrIdx valIdx :: rest) env =
      .writeMem (envGet env addrIdx).as64 (encodeStoreVal w (envGet env valIdx))
        (evalMonadicOps symAddr allocaBase rest env) := rfl

theorem evalMonadicOps_storePair64_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {addrIdx val1Idx val2Idx : Nat}
    {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.storePair64 addrIdx val1Idx val2Idx :: rest) env =
      .writeMem (envGet env addrIdx).as64
        (Arm64.leBytes64 (envGet env val1Idx).as64 ++ Arm64.leBytes64 (envGet env val2Idx).as64)
        (evalMonadicOps symAddr allocaBase rest env) := rfl

theorem evalMonadicOps_storeD_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {addrIdx valIdx : Nat}
    {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.storeD addrIdx valIdx :: rest) env =
      .writeMem (envGet env addrIdx).as64
        (Arm64.leBytes64 ((envGet env valIdx).as128.truncate 64))
        (evalMonadicOps symAddr allocaBase rest env) := rfl

theorem evalMonadicOps_storeQ_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {addrIdx valIdx : Nat}
    {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.storeQ addrIdx valIdx :: rest) env =
      .writeMem (envGet env addrIdx).as64
        (Arm64.leBytes128 (envGet env valIdx).as128)
        (evalMonadicOps symAddr allocaBase rest env) := rfl

theorem evalMonadicOps_storePairQ_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {addrIdx val1Idx val2Idx : Nat}
    {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.storePairQ addrIdx val1Idx val2Idx :: rest) env =
      .writeMem (envGet env addrIdx).as64
        (Arm64.leBytes128 (envGet env val1Idx).as128 ++ Arm64.leBytes128 (envGet env val2Idx).as128)
        (evalMonadicOps symAddr allocaBase rest env) := rfl

theorem evalMonadicOps_storeVecN_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {q : Bool} {addrIdx : Nat} {valIdxs : List Nat}
    {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.storeVecN q addrIdx valIdxs :: rest) env =
      .writeMem (envGet env addrIdx).as64
        (encodeVecN q (envGetList env valIdxs))
        (evalMonadicOps symAddr allocaBase rest env) := rfl

theorem evalMonadicOps_loadAtomic_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {w : MemWidth} {out64 : Bool} {addrIdx : Nat}
    {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.loadAtomic w out64 addrIdx :: rest) env =
      .readAtomic (envGet env addrIdx).as64 w fun bs =>
        evalMonadicOps symAddr allocaBase rest (decodeLoadVal w false out64 bs :: env) := rfl

theorem evalMonadicOps_storeAtomic_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {w : MemWidth} {addrIdx valIdx : Nat}
    {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.storeAtomic w addrIdx valIdx :: rest) env =
      .writeAtomic (envGet env addrIdx).as64 w (encodeStoreVal w (envGet env valIdx))
        (evalMonadicOps symAddr allocaBase rest env) := rfl

theorem evalMonadicOps_atomicRmw_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {op : AtomicRmwOp} {w : MemWidth} {out64 : Bool}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.atomicRmw op w out64 addrIdx valIdx :: rest) env =
      .atomicRmwOp op w (envGet env addrIdx).as64 (envGet env valIdx).as64 fun bs =>
        evalMonadicOps symAddr allocaBase rest (decodeLoadVal w false out64 bs :: env) := rfl

theorem evalMonadicOps_cas_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {w : MemWidth} {out64 : Bool}
    {addrIdx cmpIdx newValIdx : Nat} {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.cas w out64 addrIdx cmpIdx newValIdx :: rest) env =
      .casOp w (envGet env addrIdx).as64 (envGet env cmpIdx).as64 (envGet env newValIdx).as64
        fun bs =>
          evalMonadicOps symAddr allocaBase rest (decodeLoadVal w false out64 bs :: env) := rfl

theorem evalMonadicOps_stxr_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {w : MemWidth} {addrIdx valIdx : Nat}
    {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.stxr w addrIdx valIdx :: rest) env =
      .stxrOp w (envGet env addrIdx).as64 (encodeStoreVal w (envGet env valIdx)) fun status =>
        evalMonadicOps symAddr allocaBase rest (.i32 status :: env) := rfl

theorem evalMonadicOps_call_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {sym : SymId} {argIdxs : List Nat} {retCount : Nat}
    {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.call sym argIdxs retCount :: rest) env =
      .call sym (envGetList env argIdxs) retCount fun retVals =>
        evalMonadicOps symAddr allocaBase rest (retVals.reverse ++ env) := rfl

theorem evalMonadicOps_callIndirect_step {symAddr : SymId → BitVec 64}
    {allocaBase : AllocaId → BitVec 64} {targetIdx : VarId} {argIdxs : List VarId}
    {retCount : Nat} {rest : List Op} {env : List Val} :
    evalMonadicOps symAddr allocaBase (.callIndirect targetIdx argIdxs retCount :: rest) env =
      .callIndirect (envGet env targetIdx).as64 (envGetList env argIdxs) retCount fun retVals =>
        evalMonadicOps symAddr allocaBase rest (retVals.reverse ++ env) := rfl

/-! ## Embedding `VDec.Extract.State` into `VDec.Extract.Monadic` -/

private theorem evalPureOp_indep_allocaBase (symAddr : SymId → BitVec 64)
    (ab1 ab2 : AllocaId → BitVec 64) (op : PureOp) (args : List Val)
    (hna : ∀ s o, op ≠ .allocaAddr s o) :
    evalPureOp symAddr ab1 op args = evalPureOp symAddr ab2 op args := by
  cases op with
  | allocaAddr s o => exact False.elim (hna s o rfl)
  | _ =>
      rcases args with _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | _⟩⟩⟩ <;> rfl

/-- `evalStateOps` is a pure specialization of `evalMonadicOps` interpreted by `evalMProgPure`. -/
theorem evalStateOps_to_monadic {symAddr : SymId → BitVec 64}
    {ab : AllocaId → BitVec 64} {ro : List ReadRegion}
    {ops : List Op} {env : List Val} {rw : List RWRegion}
    {res : List Val × List RWRegion}
    (h : evalStateOps symAddr ro ops env rw = some res) :
    evalMProgPure ro (evalMonadicOps symAddr ab ops env) rw = some res := by
  induction ops generalizing env rw with
  | nil =>
      simpa [evalStateOps, evalMonadicOps, evalMProgPure] using h
  | cons op rest ih =>
      cases op with
      | pure pop argIdxs =>
          have hna : isStateOp (.pure pop argIdxs) = true := by
            cases pop <;> first | rfl | (simp [evalStateOps] at h)
          rw [evalStateOps_pure_step hna] at h
          have hna' : ∀ s o, pop ≠ PureOp.allocaAddr s o := by
            intro s o hc; subst hc; simp [isStateOp] at hna
          rw [evalPureOp_indep_allocaBase symAddr (fun _ => 0#64) ab pop _ hna'] at h
          exact ih h
      | load w signed out64 addrIdx =>
          simp only [evalStateOps, Bind.bind, Option.bind] at h
          simp only [evalMonadicOps, evalMProgPure]
          cases hr : readStateMem ro rw (envGet env addrIdx).as64 w with
          | none => simp [hr] at h
          | some bs =>
              simp only [hr] at h
              exact ih h
      | loadPair64 addrIdx =>
          simp only [evalStateOps, Bind.bind, Option.bind] at h
          simp only [evalMonadicOps, evalMProgPure]
          cases hr : readStateMem16 ro rw (envGet env addrIdx).as64 with
          | none => simp [hr] at h
          | some bs =>
              simp only [hr] at h
              exact ih h
      | loadD addrIdx =>
          simp only [evalStateOps, Bind.bind, Option.bind] at h
          simp only [evalMonadicOps, evalMProgPure]
          cases hr : readStateMem ro rw (envGet env addrIdx).as64 .X64 with
          | none => simp [hr] at h
          | some bs =>
              simp only [hr] at h
              exact ih h
      | store w addrIdx valIdx =>
          simp only [evalStateOps, Bind.bind, Option.bind] at h
          simp only [evalMonadicOps, evalMProgPure]
          cases hw : writeRWRegions rw (envGet env addrIdx).as64
              (encodeStoreVal w (envGet env valIdx)) with
          | none => simp [hw] at h
          | some rw' =>
              simp only [hw] at h
              exact ih h
      | storePair64 addrIdx val1Idx val2Idx =>
          simp only [evalStateOps, Bind.bind, Option.bind] at h
          simp only [evalMonadicOps, evalMProgPure]
          cases hw : writeRWRegions rw (envGet env addrIdx).as64
              (Arm64.leBytes64 (envGet env val1Idx).as64 ++
               Arm64.leBytes64 (envGet env val2Idx).as64) with
          | none => simp [hw] at h
          | some rw' =>
              simp only [hw] at h
              exact ih h
      | undef64 => simp [evalStateOps] at h
      | loadQ _ => simp [evalStateOps] at h
      | loadPairQ _ => simp [evalStateOps] at h
      | loadVecN _ _ _ => simp [evalStateOps] at h
      | storeD _ _ => simp [evalStateOps] at h
      | storeQ _ _ => simp [evalStateOps] at h
      | storePairQ _ _ _ => simp [evalStateOps] at h
      | storeVecN _ _ _ => simp [evalStateOps] at h
      | loadAtomic _ _ _ => simp [evalStateOps] at h
      | storeAtomic _ _ _ => simp [evalStateOps] at h
      | atomicRmw _ _ _ _ _ => simp [evalStateOps] at h
      | cas _ _ _ _ _ => simp [evalStateOps] at h
      | stxr _ _ _ => simp [evalStateOps] at h
      | call _ _ _ => simp [evalStateOps] at h
      | callIndirect _ _ _ => simp [evalStateOps] at h

/-- `evalStateFuel` is a pure specialization of `evalMonadicFuel` interpreted by `evalMProgPure`. -/
theorem evalStateFuel_to_monadic {fn : IRFn} {symAddr : SymId → BitVec 64}
    {ab : AllocaId → BitVec 64} {ro : List ReadRegion}
    {fuel : Nat} {bid : BlockId} {args : List Val} {rw : List RWRegion}
    {res : List Val × List RWRegion}
    (h : evalStateFuel fn symAddr ro fuel bid args rw = some res) :
    evalMProgPure ro (evalMonadicFuel fn symAddr ab fuel bid args) rw = some res := by
  induction fuel generalizing bid args rw with
  | zero => simp [evalStateFuel] at h
  | succ fuel ih =>
      simp only [evalStateFuel, Bind.bind, Option.bind] at h
      cases hblk : fn.blocks[bid]? with
      | none => simp [hblk] at h
      | some blk =>
          simp only [hblk] at h
          rw [evalMonadicFuel_succ_blk hblk, evalMProgPure_bind]
          cases hops : evalStateOps symAddr ro blk.ops args.reverse rw with
          | none => simp [hops] at h
          | some st =>
              simp only [hops] at h
              rw [evalStateOps_to_monadic hops]
              simp only [Option.bind_some]
              cases hterm : blk.term with
              | ret vs =>
                  simp only [hterm] at h
                  simpa [evalMProgPure] using h
              | jump tgt jargs =>
                  simp only [hterm] at h
                  exact ih h
              | condBr c tTgt tArgs fTgt fArgs =>
                  simp only [hterm] at h
                  split at h
                  · rename_i hc
                    simp only [hc, ↓reduceIte]
                    exact ih h
                  · rename_i hc
                    simp only [hc, Bool.false_eq_true, ↓reduceIte]
                    exact ih h
              | switch scrut cases =>
                  simp only [hterm] at h
                  cases hsw : lookupSwitch (envGet st.1 scrut).as64 cases with
                  | none => simp [hsw] at h
                  | some arm =>
                      simp only [hsw] at h ⊢
                      exact ih h
              | tailCall _ _ => simp [hterm] at h
              | callNoRet _ _ => simp [hterm] at h
              | tailCallIndirect _ _ => simp [hterm] at h
              | unreachable => simp [hterm] at h

/-- Monotonicity of `evalMProgPure` on `evalMonadicFuel` in the fuel parameter. -/
theorem evalMProgPure_fuel_mono {fn : IRFn} {symAddr : SymId → BitVec 64}
    {ab : AllocaId → BitVec 64} {ro : List ReadRegion}
    {fuel1 fuel2 : Nat} {bid : BlockId} {args retVals : List Val}
    {rw rw' : List RWRegion}
    (hle : fuel1 ≤ fuel2)
    (heval : evalMProgPure ro (evalMonadicFuel fn symAddr ab fuel1 bid args) rw =
      some (retVals, rw')) :
    evalMProgPure ro (evalMonadicFuel fn symAddr ab fuel2 bid args) rw = some (retVals, rw') := by
  induction fuel1 generalizing fuel2 bid args rw with
  | zero => simp [evalMonadicFuel, evalMProgPure] at heval
  | succ f1 ih =>
      cases fuel2 with
      | zero => omega
      | succ f2 =>
          have hle' : f1 ≤ f2 := Nat.le_of_succ_le_succ hle
          rw [evalMonadicFuel_succ] at heval ⊢
          cases hblk : fn.blocks[bid]? with
          | none => simp [hblk, evalMProgPure] at heval
          | some blk =>
              simp only [hblk, evalMProgPure_bind] at heval ⊢
              cases hops : evalMProgPure ro (evalMonadicOps symAddr ab blk.ops args.reverse) rw with
              | none => simp [hops] at heval
              | some st =>
                  simp only [hops, Option.bind_some] at heval ⊢
                  cases hterm : blk.term with
                  | ret vs => simpa [hterm] using heval
                  | jump tgt jargs =>
                      simp only [hterm] at heval ⊢
                      exact ih hle' heval
                  | condBr c tTgt tArgs fTgt fArgs =>
                      simp only [hterm] at heval ⊢
                      split at heval
                      · rename_i hc
                        simp only [hc, ↓reduceIte]
                        exact ih hle' heval
                      · rename_i hc
                        simp only [hc, Bool.false_eq_true, ↓reduceIte]
                        exact ih hle' heval
                  | switch scrut cases =>
                      simp only [hterm] at heval ⊢
                      cases hsw : lookupSwitch (envGet st.1 scrut).as64 cases with
                      | none => simp [hsw, evalMProgPure] at heval
                      | some arm =>
                          simp only [hsw] at heval ⊢
                          exact ih hle' heval
                  | tailCall _ _ => simp [hterm, evalMProgPure] at heval
                  | tailCallIndirect _ _ => simp [hterm, evalMProgPure] at heval
                  | callNoRet _ _ => simp [hterm, evalMProgPure] at heval
                  | unreachable => simp [hterm, evalMProgPure] at heval

end VDec.Extract
