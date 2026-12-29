# Transaction FIFO TLA+ Formal Specification

Standalone formal specification of the lock-free shared-VMO protocol in
`//src/storage/fxfs/transaction_fifo` (`header.rs`, `writer.rs`, `reader.rs`),
modeled after the standalone design-model pattern in
`//zircon/system/ulib/concurrent/models/chainlock_tla/`.

TLC is **not** wired into Fuchsia CQ because Java and `tla2tools.jar` are not
in-tree prebuilts. Treat this specification as a **best-effort design
verification artifact** (similar to `chainlock_tla`), not a required manual gate
for every CL; CQ-enforced Rust tests remain the primary regression check.

## Validation Status

Treat this model as an **experimental, best-effort** design artifact rather than
a formally certified proof; the specification has not been audited line-by-line
against the Rust implementation.

During development, confidence in spec-to-code alignment and predictiveness was
built through three checks rather than full line-by-line inspection:

1. *Execution trace replay (removed before landing):* Temporary Rust test hooks
   forced specific concurrent interleavings and emitted event traces that were
   replayed step-for-step through TLC to confirm real execution traces
   satisfied the spec's transitions and invariants. (The hooks and trace
   harness were stripped prior to landing to avoid intruding on production
   code.)
2. *Negative / mutation checks:* Faulty transitions and broken traces were
   injected to confirm TLC catches invalid interleavings -- for example,
   omitting `FIFO_READABLE_SIGNAL` re-assertion on commit to break
   `LivenessReadableWakeup`, skipping the pre-seal drain to break
   `InvCompactionLinearizability`, and dropping reader-local credit tracking
   to trip `InvHonestNeverTamperAborts`.
3. *Targeted inspection of key invariants:* High-value invariants (such as
   `InvCreditConservation`, `InvCompactionLinearizability`, and the split
   clear/recheck wakeup handshakes) were traced selectively across the spec to
   verify they model the Rust code's guarantees.

## Files

- `TransactionFifo.tla`: Core TLA+ specification covering honest concurrent
  execution (`InvHonestSafety` + `PropCloseMonotonic` + `SpecFair` wakeup/CAS
  liveness) and adversarial shared-VMO peer containment (`InvAdversarialSafety`
  + `PropAdversarialTamperSafety` + `PropCloseMonotonic`).
- `TransactionFifo.cfg`: Honest-peer exhaustive safety (`InvHonestSafety`,
  including `InvReadableSignalWhenQuiescent` and `InvHonestNeverTamperAborts`),
  pointer/layer wrap-around (`InitPtr = 5, SeqMod = 6; InitLayer = 3, LayerMod = 4`),
  credit CAS contention (`MaxCredit = 3`), two concurrent `wait_for_data` callers
  (`NumReaderWaiters = 2`), split clear/recheck wait handoffs, and 5 temporal
  properties (`LivenessReadableWakeup`, `LivenessWritableWakeup`,
  `LivenessCloseWakesWaiters`, `LivenessReaderCasTerminates`,
  `PropCloseMonotonic`).
- `TransactionFifoSafetyLarge.cfg`: Larger 3-slot, 5-tx, 2-seal safety check
  (`InvHonestSafety` + `PropCloseMonotonic`) exercising `SeqMod` and `LayerMod`
  wrap-around (`InitPtr = 4, SeqMod = 6; InitLayer = 5, LayerMod = 6`).
- `AdversarialPeer.cfg`: Adversarial shared-memory peer model checking
  `InvAdversarialSafety`, `PropAdversarialTamperSafety`, and `PropCloseMonotonic`
  across sealing, draining, and credit accounting (including `AddCredit` CAS
  retries, tamper aborts, and livelock exhaustion).
- `AdversarialCommitCas.cfg`: 2-slot adversarial configuration checking
  `InvAdversarialSafety`, `PropAdversarialTamperSafety`, and `PropCloseMonotonic`
  for `ReaderCommit` CAS retries, tamper aborts, and livelock exhaustion
  (`Capacity + 1` attempts) after partial drains.

## Key Design Invariants Modeled

At a high level, the specification captures both the cooperative LSM consistency
requirements from the external-volumes design and the untrusted-peer bounds:

- **Compaction / LSM Layer Consistency ("Writing Metadata"):**
  1. *If a mutation `M` is in layer `N` in Fxfs's LSM tree, then `M` is also in
     layer `N` in Starnix's LSM tree.* Enforced by:
     - `InvCompactionLinearizability`: every `ApplyDrain` checks
       `RangeLayerMismatch` (`s.writerLayer = fxfsActiveLayer`), latching
       `linearizabilityViolation = TRUE` if any entry is delivered to a
       mismatched layer.
     - `InvFifoOrder` and `InvNoSlotOverwrite`: guarantee honest-peer entries
       are not dropped, duplicated, reordered, or overwritten before Fxfs drains
       them.
     - `InvWriterLayerMonotonic`: ensures stale or out-of-order `watch_layers`
       notifications (`WriterAdvanceLayerSeqTo`) never roll `writerLayerSeq`
       backward.
  2. *If a mutation `M` is in a sealed layer `N > 0` in Starnix's LSM tree, then
     `M` is also in layer `N` in Fxfs's LSM tree* (Fxfs may temporarily lag
     behind Starnix in the active mutable layer). Enforced by
     `ReaderSealCasSuccess`, `ReaderSealFinishDrain`, and
     `LivenessReaderCasTerminates`: Starnix only seals layer `L -> L + 1` after
     `ReaderSealCasSuccess` increments `sharedLayerSeq` and freezes
     `capturedWrite`, and `ReaderSealFinishDrain` drains all pre-seal entries in
     `[readerLastKnownWrite, capturedWrite)` into `fxfsActiveLayer = L` before
     advancing `fxfsActiveLayer` to `L + 1`.
- **Untrusted-Peer Reservation & Tamper Safety:**
  - `InvCreditConservation` and `PropAdversarialTamperSafety` verify that an
    adversarial writer cannot fool Fxfs into granting or draining more metadata
    credit than Fxfs issued, nor cause `FifoReader` to commit a shared-header or
    credit update when shared memory violates expected invariants.

## Running TLC Locally

### Prerequisites

1. A JVM (`java` in `PATH`).
2. `tla2tools.jar` downloaded from
   [TLA+ releases](https://github.com/tlaplus/tlaplus/releases) (for example to
   `~/.cache/tlaplus/tla2tools.jar`).

### Run All Four Model Configurations

Run from `src/storage/fxfs/transaction_fifo/formal/` (`-cleanup -metadir` keeps
TLC working files in `/tmp` instead of creating a `states/` directory inside the
checkout):

```bash
cd src/storage/fxfs/transaction_fifo/formal
TLA_JAR="${TLA2TOOLS_JAR:-$HOME/.cache/tlaplus/tla2tools.jar}"

# 1. Honest safety + 5 temporal properties (baseline: 154,791 distinct states)
java -XX:+UseParallelGC -cp "$TLA_JAR" tlc2.TLC \
  -cleanup -metadir /tmp/tlc_meta -workers auto \
  -config TransactionFifo.cfg TransactionFifo.tla

# 2. Larger ring wrap-around & multi-seal safety (baseline: 111,202 distinct states)
java -XX:+UseParallelGC -cp "$TLA_JAR" tlc2.TLC \
  -cleanup -metadir /tmp/tlc_meta -deadlock -workers auto \
  -config TransactionFifoSafetyLarge.cfg TransactionFifo.tla

# 3. Adversarial shared-VMO peer containment (baseline: 1,038,153 distinct states)
java -XX:+UseParallelGC -cp "$TLA_JAR" tlc2.TLC \
  -cleanup -metadir /tmp/tlc_meta -deadlock -workers auto \
  -config AdversarialPeer.cfg TransactionFifo.tla

# 4. Adversarial ReaderCommit CAS retry & livelock (baseline: 306,752 distinct states)
java -XX:+UseParallelGC -cp "$TLA_JAR" tlc2.TLC \
  -cleanup -metadir /tmp/tlc_meta -deadlock -workers auto \
  -config AdversarialCommitCas.cfg TransactionFifo.tla
```

All four runs should complete with `0` errors and `No error has been found`.
(`TransactionFifo.cfg` omits `-deadlock` because `SpecFair` + `ClosedTerminal`
requires deadlock freedom for temporal liveness.)

## Loom Weak-Memory Concurrency Tests

In addition to this sequentially consistent TLA+ model, C11/ARM64 weak-memory
atomics and signal-waiter races are verified in CQ by host Loom tests:

```bash
fx test --host //src/storage/fxfs/transaction_fifo:transaction_fifo_loom_test -o
```

## Optional Re-Verification Guide (Best-Effort)

### When Re-Verification Is Most Useful

When making substantial changes to the shared-VMO synchronization protocol,
running TLC locally is most useful for changes touching:
- `SharedStateWord` bitfield layout, wrapping sequence arithmetic, or header
  validation predicates (`src/header.rs`).
- Reader CAS retry bounds (`capacity_slots + 1`), `add_available_metadata_space`,
  or fail-closed tamper checks (`src/reader.rs`).
- Writer credit reservation, slot publication order, or forward `layer_seq`
  tracking (`src/writer.rs`).
- Compaction sealing (`seal_layer_and_drain`), deferred batch commit
  (`drain_batch` / `commit_batch`), or sticky signal handoffs (`wait_for_room` /
  `wait_for_data`).

Re-verification is unnecessary for new `WireCommand` / `WireTransaction`
payload variants, logging/metrics, or refactors that preserve atomic step
boundaries, fail-closed checks, and signal transitions.

### Rust-to-TLA+ Correspondence

| Rust Symbol / Method | TLA+ Spec Operators / Invariants |
|---|---|
| `src/header.rs`: `SharedStateWord` wrapping arithmetic | `AddPtr`, `SubPtr`, `UsedSlots`, `IsFull`, `IsEmpty`, `AddLayer`, `SubLayer`, `IsNewerLayer` |
| `src/header.rs`: `try_advance_read_ptr`, `try_seal_layer` | `TryAdvanceReadPtrValid`, `TrySealLayerValid` |
| `src/writer.rs`: `reserve_metadata_space`, `write_transaction` | `WriterBeginWrite`, `WriterCommitWrite`, `InvCreditExactHonest` |
| `src/writer.rs`: `advance_layer_seq_to` | `WriterAdvanceLayerSeqTo`, `InvWriterLayerMonotonic` |
| `src/writer.rs`: `wait_for_room` | `WriterWaitInitialCheck`, `WriterWaitClear`, `WriterWaitRecheck`, `WriterWaitWake`, `LivenessWritableWakeup` |
| `src/reader.rs`: `close` | `ReaderClose`, `InvCloseConsistent`, `PropCloseMonotonic`, `LivenessCloseWakesWaiters` |
| `src/reader.rs`: `try_update_atomic_bounded` | `InvReaderCasBounded`, `InvHonestNeverExhaustsCas`, `InvHonestNeverTamperAborts`, `*LivelockAbort`, `LivenessReaderCasTerminates` |
| `src/reader.rs`: `add_available_metadata_space` | `ReaderAddCreditStart`, `ReaderAddCreditCasSuccess`, `ReaderAddCreditCasRetry`, `ReaderAddCreditTamperAbort`, `ReaderAddCreditLivelockAbort`, `PropAdversarialTamperSafety` |
| `src/reader.rs`: `drain_batch`, credit validation | `ReaderDrainBatch`, `RangeReservedCount`, `ApplyDrain`, `SaturatingSub`, `InvCreditConservation`, `InvFifoOrder`, `PropAdversarialTamperSafety` |
| `src/reader.rs`: `seal_layer_and_drain` | `ReaderSealStart`, `ReaderSealCasSuccess`, `ReaderSealCasRetry`, `ReaderSealTamperAbort`, `ReaderSealLivelockAbort`, `ReaderSealFinishDrain`, `InvCompactionLinearizability`, `PropAdversarialTamperSafety` |
| `src/reader.rs`: `commit_batch` | `ReaderCommitStart`, `ReaderCommitCasSuccess`, `ReaderCommitCasRetry`, `ReaderCommitTamperAbort`, `ReaderCommitLivelockAbort`, `InvNoSlotOverwrite`, `InvUncommittedBatchExclusivity`, `InvReadableSignalWhenQuiescent`, `PropAdversarialTamperSafety` |
| `src/reader.rs`: `wait_for_data` | `ReaderWaitInitialCheck`, `ReaderWaitClear`, `ReaderWaitRecheck`, `ReaderWaitWake`, `InvReadableSignalWhenQuiescent`, `LivenessReadableWakeup` |

### Best-Effort Re-Verification Checklist

1. **Diff Rust against mapped TLA+ actions**: For changed methods in the table
   above, inspect their TLA+ counterparts and check whether preconditions,
   atomic step boundaries, signal clear/re-assert transitions, and fail-closed
   branches still match the Rust implementation.
2. **Update the spec**: Edit `TransactionFifo.tla` (and `.cfg` bounds or
   invariants if new state or properties were introduced).
3. **Run TLC across all 4 `.cfg` files**: Confirm zero invariant violations,
   zero liveness counterexamples, and zero deadlocks.
4. **Sanity-check new defenses (non-vacuity)**: If adding a new invariant,
   liveness property, or guard, briefly test with an intentional single-change
   mutation in the model (or reversed guard) that TLC produces the expected
   counterexample, then restore the real transition.
5. **Run CQ-enforced Loom & target Rust tests**:
   ```bash
   fx test --host //src/storage/fxfs/transaction_fifo:transaction_fifo_loom_test -o
   fx test //src/storage/fxfs/transaction_fifo:transaction-fifo-tests
   ```

## Threat Models & Out-of-Model Assumptions

The specification models **two distinct threat models**:

1. **Honest Peer (`MaxAdversaryOps = 0`)**:
   - Models legitimate concurrent `FifoWriter` (`writer.rs`) and `FifoReader`
     (`reader.rs`) tasks, up to `NumWriterWaiters` concurrent `wait_for_room`
     callers, up to `NumReaderWaiters` concurrent `wait_for_data` callers, and
     a consumer loop clearing `FIFO_READABLE_SIGNAL` while holding an
     uncommitted `ReadBatch`.
   - Verifies both safety (`InvHonestSafety`, including no false-positive
     tamper or livelock aborts) and temporal safety/liveness
     (`PropCloseMonotonic`, `SpecFair`).
2. **Adversarial / Byzantine Peer (`MaxAdversaryOps > 0`)**:
   - Models a malicious peer corrupting shared VMO header fields
     (`shared_state` read/write pointers, layer increment/rollback, and CAS
     livelock toggling; `available_metadata_space` shaving/inflation/toggling)
     and injecting unbacked reserving slot writes.
   - Verifies fail-closed reader isolation, fail-closed tamper detection on
     every committed `AddCredit`/`Drain`/`Seal`/`Commit` step
     (`PropAdversarialTamperSafety`), monotonic writer layer tracking, credit
     conservation (`totalReservedDrained <= totalCredited`), and bounded CAS
     retry termination (`readerCasAttempts <= Capacity`) via
     `InvAdversarialSafety` and `PropAdversarialTamperSafety` across
     `AdversarialPeer.cfg` and `AdversarialCommitCas.cfg`.

**Explicit Out-of-Model Assumptions** (NOT verified by TLC):
- **Sequential Consistency**: TLC explores sequentially consistent interleavings;
  the load-bearing slot-payload and metadata-credit `Acquire`/`Release`/`AcqRel`
  happens-before edges on `shared_state` and payload slots are verified
  exhaustively (`preemption_bound = None`) by the signal-free tests in
  `//src/storage/fxfs/transaction_fifo:transaction_fifo_loom_test` (defensive
  barriers on `fifo_state` and non-load-bearing RMW halves are retained without
  relying on Loom to require them). Concurrent weak-memory signal/waiter
  wakeup-liveness races are separately verified by the Loom waiter tests (at
  `preemption_bound = Some(3)` under synchronous signal locking).
- **Infallible `vmo.signal()` & Fused Atomic+Signal Steps**: `vmo.signal()`
  failure on a valid open VMO handle is unreachable/fatal and assumed
  infallible. Atomic state updates and trailing `vmo.signal()` syscalls are
  modeled as fused steps, while `wait_for_room` and `wait_for_data`
  clear-then-recheck sequences are modeled as separate `Clear` and `Recheck`
  actions so interleavings between clearing a signal and re-reading
  `shared_state` are explored.
- **Writable VMO & `ZX_RIGHT_SIGNAL` DoS Scope**: Because `FifoWriter` requires
  `ZX_RIGHT_SIGNAL` on the VMO (to assert `FIFO_READABLE_SIGNAL` and clear
  `FIFO_WRITABLE_SIGNAL`) and a writable VMO mapping, an adversarial peer can
  also clear `FIFO_CLOSED_SIGNAL`/`FIFO_READABLE_SIGNAL` or overwrite
  `fifo_state` (offset 16). That affects only DoS/liveness -- not Fxfs memory
  or metadata-credit safety -- because `FifoReader::is_closed()` checks its
  process-private `self.closed` flag rather than shared `fifo_state`.
- **Unmodeled Reader Paths & External Close**: `ReaderClose` may fire while
  `readerWaiterPhases` waiters are parked (modeling an external
  `FIFO_CLOSED_SIGNAL` on a duplicated VMO handle rather than
  `FifoReader::close(&mut self)` overlapping `&self`), while `&mut self` methods
  (`AddCredit`, `Drain`, `Seal`, `Commit`) require `AllReaderWaitersIdle`.
  `drain_batch_if_any_match`'s two-pass scan and in-place payload byte TOCTOU
  corruption are excluded (slots hold decoded tags).
- **No mid-operation host process crash**: Process termination is modeled
  exclusively via explicit `ReaderClose`.
