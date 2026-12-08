/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.IR.WP

/-!
# `IRProofLib` Loop & Resource-Unpacking Combinators (`VDec.IR.Loop`)

- **Layer / Role**: Untrusted proof combinators (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `IRReaches.nat_loop`: strong-induction / measure-based loop cutpoint combinator over `IRReaches`.
  - `IRReaches.wf_loop`: general well-founded loop combinator over `IRReaches`.
  - `IRReaches.frame_const`: frame a loop-invariant resource `F` out of an entire `IRReaches` proof.
  - `IRReaches.unpack_exists` / `IRReaches.unpack_pure`: unpack `∃ₛ` and `⌜φ⌝` inside a spatial
    precondition without manual `sep_perm`.
-/

public section

set_option autoImplicit false

namespace VDec.IR

open Carbon

/-- Well-founded loop combinator for `IRReaches`: prove the loop invariant at cutpoint `bid`
    assuming it holds at all strictly smaller states under a well-founded relation `r`. -/
theorem IRReaches.wf_loop {α : Type} {r : α → α → Prop} (hwf : WellFounded r)
    {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId}
    (argsOf : α → List Val) (invOf : α → SepProp)
    (hstep : ∀ s : α,
      (∀ s' : α, r s' s → IRReaches fn callees allocaBase post bid (argsOf s') (invOf s') tailPost) →
      IRReaches fn callees allocaBase post bid (argsOf s) (invOf s) tailPost)
    (s0 : α) :
    IRReaches fn callees allocaBase post bid (argsOf s0) (invOf s0) tailPost :=
  hwf.induction s0 hstep

/-- Measure-based (`Nat`) strong-induction loop combinator for `IRReaches`. -/
theorem IRReaches.nat_loop {α : Type} (measure : α → Nat)
    {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId}
    (argsOf : α → List Val) (invOf : α → SepProp)
    (hstep : ∀ s : α,
      (∀ s' : α, measure s' < measure s →
        IRReaches fn callees allocaBase post bid (argsOf s') (invOf s') tailPost) →
      IRReaches fn callees allocaBase post bid (argsOf s) (invOf s) tailPost)
    (s0 : α) :
    IRReaches fn callees allocaBase post bid (argsOf s0) (invOf s0) tailPost :=
  IRReaches.wf_loop (InvImage.wf measure Nat.lt_wfRel.wf) argsOf invOf hstep s0

/-- Frame a constant resource `F` out of an `IRReaches` derivation while adjusting both the normal
    and tail-call postconditions via `hpost` and `htail`. -/
theorem IRReaches.frame_const_tail {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {post1 post2 tailPost1 tailPost2 : List Val → SepProp} {bid : BlockId} {args : List Val}
    {P F : SepProp}
    (hpost : ∀ vs, post1 vs ∗ F ⊢ post2 vs)
    (htail : ∀ vs, tailPost1 vs ∗ F ⊢ tailPost2 vs)
    (h : IRReaches fn callees allocaBase post1 bid args P tailPost1) :
    IRReaches fn callees allocaBase post2 bid args (P ∗ F) tailPost2 :=
  IRReaches.mono_posts hpost htail (IRReaches.frame F h)

/-- Frame a constant resource `F` out of an `IRReaches` derivation while adjusting the postcondition
    via `hpost` (automatically handling both `tailPost = post` and `tailPost2 = tailPost1 ∗ F`). -/
theorem IRReaches.frame_const {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {post1 post2 tailPost1 tailPost2 : List Val → SepProp} {bid : BlockId} {args : List Val}
    {P F : SepProp}
    (hpost : ∀ vs, post1 vs ∗ F ⊢ post2 vs)
    (h : IRReaches fn callees allocaBase post1 bid args P tailPost1)
    [ht : TailPostEntails (fun vs => post1 vs ∗ F) post2 (fun vs => tailPost1 vs ∗ F) tailPost2] :
    IRReaches fn callees allocaBase post2 bid args (P ∗ F) tailPost2 :=
  IRReaches.mono_posts hpost (ht.entails hpost) (IRReaches.frame F h)

/-- Distribute `∃ₛ` out of the left factor of `∗`. -/
protected theorem sepExists_sepConj_left {α : Sort _} (Φ : α → SepProp) (Q : SepProp) :
    (∃ₛ x, Φ x) ∗ Q ⊢ ∃ₛ x, (Φ x ∗ Q) :=
  sepImp_elim (sepExists_elim fun x => sepImp_intro (sepExists_intro (fun y => Φ y ∗ Q) x))

/-- Unpack an existential resource `∃ₛ x, Φ x` from any spatial precondition `P ⊢ (∃ₛ x, Φ x) ∗ R`. -/
theorem IRReaches.unpack_exists {α : Sort _} {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {P R : SepProp} {Φ : α → SepProp}
    (hpre : P ⊢ (∃ₛ x, Φ x) ∗ R)
    (hk : ∀ x : α, IRReaches fn callees allocaBase post bid args (Φ x ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args P tailPost :=
  IRReaches.conseq (Entails.trans hpre (VDec.IR.sepExists_sepConj_left Φ R)) (IRReaches.exists_left hk)

/-- Unpack a pure fact `⌜φ⌝` from any spatial precondition `P ⊢ ⌜φ⌝ ∗ R`. -/
theorem IRReaches.unpack_pure {φ : Prop} {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {P R : SepProp}
    (hpre : P ⊢ ⌜φ⌝ ∗ R)
    (hk : φ → IRReaches fn callees allocaBase post bid args R tailPost) :
    IRReaches fn callees allocaBase post bid args P tailPost :=
  IRReaches.conseq hpre (IRReaches.pure_left hk)

end VDec.IR
