-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Assumptions
import Spec
import Extracted

/-!
# Correctness Proofs for `ebpf_core` (`proof/Proof.lean`)

Provides proof entry points discharging every theorem in `spec/Contract.lean`.
-/

namespace StarnixEbpf.Proof

open Aeneas.Std
open StarnixEbpf.Assumptions
open StarnixEbpf.Spec

theorem ebpf_instruction_set_code_roundtrip
    (insn : ebpf_core.api.EbpfInstruction) (opcode : U8) :
    ∃ insn',
      ebpf_core.api.EbpfInstruction.set_code insn opcode = .ok insn' ∧
      ebpf_core.api.EbpfInstruction.code insn' = .ok opcode := by
  sorry

theorem apply_endianness_be_involutive
    (w : ebpf_core.api.DataWidth) (v : U64) :
    ∃ v1 v2,
      ebpf_core.api.apply_endianness true w v = .ok v1 ∧
      ebpf_core.api.apply_endianness true w v1 = .ok v2 ∧
      v2.bv = v.bv &&& (DataWidth.ofCore w).valMask64 := by
  sorry

theorem u64_range_add_sound
    (r1 r2 : ebpf_core.scalar_value.U64Range) (x y : BitVec 64)
    (hx : ConcretizesRange64 r1 x)
    (hy : ConcretizesRange64 r2 y) :
    ∃ rOut,
      ebpf_core.scalar_value.U64Range.add_range r1 r2 = .ok rOut ∧
      ConcretizesRange64 rOut (x + y) := by
  sorry

theorem u64_scalar_add_sound
    (d1 d2 : ebpf_core.scalar_value.U64ScalarValueData)
    (x1 x2 y1 y2 : BitVec 64)
    (hx : ConcretizesScalar64Rel2 d1 x1 x2)
    (hy : ConcretizesScalar64Rel2 d2 y1 y2) :
    ∃ dOut,
      ebpf_core.scalar_value.U64ScalarValueData.add_scalar d1 d2 = .ok dOut ∧
      ConcretizesScalar64Rel2 dOut (x1 + y1) (x2 + y2) := by
  sorry

theorem u64_scalar_bitand_sound
    (d1 d2 : ebpf_core.scalar_value.U64ScalarValueData)
    (x1 x2 y1 y2 : BitVec 64)
    (hx : ConcretizesScalar64Rel2 d1 x1 x2)
    (hy : ConcretizesScalar64Rel2 d2 y1 y2) :
    ∃ dOut,
      ebpf_core.scalar_value.U64ScalarValueData.bitand_scalar d1 d2 = .ok dOut ∧
      ConcretizesScalar64Rel2 dOut (x1 &&& y1) (x2 &&& y2) := by
  sorry

theorem cbpf_to_ebpf_core_nonempty_on_ok
    (bpf_code : Slice ebpf_core.api.SockFilter)
    (config : ebpf_core.converter.CbpfConfig)
    (ebpf_code : alloc.vec.Vec ebpf_core.api.EbpfInstruction)
    (h_ok : ebpf_core.converter.cbpf_to_ebpf_core bpf_code config =
      .ok (.Ok ebpf_code)) :
    0 < ebpf_code.val.length := by
  sorry

theorem verify_program_core_implies_safe_and_terminating
    {L : Type} (loggerInst : ebpf_core.verifier.CoreVerifierLogger L)
    (rawCode : alloc.vec.Vec ebpf_core.api.EbpfInstruction)
    (cctx : ebpf_core.verifier.CoreCallingContext)
    (logger logger' : L)
    (verified : ebpf_core.verifier.VerifiedEbpfProgram)
    (env : ExecEnv)
    (mkInit : HostLayout → SecretInit → MachineState)
    (h_logger : ValidVerifierLogger loggerInst)
    (h_entry : EntryStatesConform cctx env mkInit)
    (h_verif : ebpf_core.verifier.verify_program_core loggerInst rawCode cctx logger =
      .ok (.Ok verified, logger')) :
    ∃ prog,
      decodeVerifiedCode verified.code.val = some prog ∧
      prog.size = verified.code.val.length ∧
      SafeAndTerminating prog env VERIFIER_MAX_STEPS mkInit := by
  sorry

theorem verify_program_core_implies_non_interfering
    {L : Type} (loggerInst : ebpf_core.verifier.CoreVerifierLogger L)
    (rawCode : alloc.vec.Vec ebpf_core.api.EbpfInstruction)
    (cctx : ebpf_core.verifier.CoreCallingContext)
    (logger logger' : L)
    (verified : ebpf_core.verifier.VerifiedEbpfProgram)
    (env : ExecEnv)
    (mkInit : HostLayout → SecretInit → MachineState)
    (h_logger : ValidVerifierLogger loggerInst)
    (h_entry : EntryStatesConform cctx env mkInit)
    (h_no_ptr_leaks : cctx.allow_ptr_leaks = false)
    (h_verif : ebpf_core.verifier.verify_program_core loggerInst rawCode cctx logger =
      .ok (.Ok verified, logger')) :
    ∃ prog,
      decodeVerifiedCode verified.code.val = some prog ∧
      prog.size = verified.code.val.length ∧
      NonInterfering prog env VERIFIER_MAX_STEPS mkInit := by
  sorry

theorem link_instructions_preserves_length
    (verified : ebpf_core.verifier.VerifiedEbpfProgram)
    (linkage : ebpf_core.program.ProgramLinkageInfo)
    (linkedCode : alloc.vec.Vec ebpf_core.api.EbpfInstruction)
    (h_link : ebpf_core.program.link_instructions verified linkage =
      .ok (.Ok linkedCode)) :
    linkedCode.val.length = verified.code.val.length := by
  sorry

theorem execute_core_simulates_run_steps
    {B : Type} (inst : ebpf_core.executor.EbpfMachineBackend B)
    (code : Slice ebpf_core.api.EbpfInstruction)
    (prog : Program) (env : ExecEnv) (layout : HostLayout) (secret : SecretInit)
    (R : B → MachineState → Prop)
    (fuel : Nat) (b : B) (st : MachineState)
    (istate : ebpf_core.executor.InterpreterState)
    (ret : BitVec 64) (finalWorld : WorldState)
    (h_sim : BackendSimulatesProgram inst code prog env layout secret R)
    (h_rel : R b st)
    (h_res : istate.result = none)
    (h_pc : istate.pc.val = st.pc)
    (h_regs : InterpreterRegsMatch layout st istate.registers)
    (h_run : runSteps prog env layout secret fuel st = some (.inl (ret, finalWorld))) :
    ∃ bFinal,
      ebpf_core.executor.execute_core_loop1 inst code b istate =
        .ok (.Ok ⟨ret⟩, bFinal) := by
  sorry

end StarnixEbpf.Proof
