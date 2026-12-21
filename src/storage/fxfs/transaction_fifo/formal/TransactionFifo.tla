--------------------------- MODULE TransactionFifo ---------------------------
(*
 * TLA+ formal specification of Fuchsia's cross-process Fxfs transaction FIFO
 * (//src/storage/fxfs/transaction_fifo), modeling both:
 *   1. An Honest Peer (FifoWriter <-> FifoReader) with lock-free CAS synchronization,
 *      deferred ReadBatch commits, compaction layer sealing, metadata credit
 *      accounting, and sticky VMO signal/waiter handoffs.
 *   2. An Adversarial Peer capable of corrupting VMO header state (`shared_state`
 *      pointers/layer rollback/livelock, `available_metadata_space` shaving or
 *      inflation) and injecting unbacked reserving writes.
 *
 * Out-of-model assumptions (explicit):
 *   - Sequential consistency (load-bearing slot-payload and metadata-credit
 *     Acquire/Release/AcqRel happens-before edges in Rust atomics are verified
 *     under C11 weak-memory semantics by
 *     `//src/storage/fxfs/transaction_fifo:transaction_fifo_loom_test`).
 *   - Infallible vmo.signal() on valid open VMO handles; atomic header updates and
 *     their trailing vmo.signal() syscalls are modeled as fused steps, while
 *     wait_for_room / wait_for_data clear(signal) and recheck sequences are
 *     split into separate Clear and Recheck steps so interleavings between
 *     clearing a signal and re-reading shared_state are explored.
 *   - Adversarial peer scope: although FifoWriter maps the VMO writable and holds
 *     ZX_RIGHT_SIGNAL (so a malicious peer could overwrite fifo_state or clear VMO
 *     signals), FifoReader::is_closed() reads private process-local state rather
 *     than shared fifo_state; such tampering only affects DoS/liveness, not Fxfs
 *     memory or metadata-credit safety, so it is excluded here.
 *   - Reader wait/close concurrency: `&mut self` methods (AddCredit, Drain, Seal,
 *     Commit) are mutually exclusive with `wait_for_data(&self)` (`AllReaderWaitersIdle`)
 *     and with each other (`readerCasOp = "None"`). `ReaderClose` requires
 *     `readerCasOp = "None"` but is still permitted while reader waiters are parked
 *     to model an external shutdown signaling `FIFO_CLOSED_SIGNAL` on a duplicated
 *     VMO handle.
 *   - `drain_batch_if_any_match`'s two-pass scan and in-place payload byte TOCTOU
 *     corruption are excluded (slots hold decoded metadata/layer/reserving tags).
 *   - No kernel/OS process crash mid-batch other than explicit ReaderClose.
 *)
EXTENDS Integers, Sequences, FiniteSets, TLC

(* ============================================================================
 * Constants & Model-Checking Bounds
 * ============================================================================ *)
CONSTANTS
    Capacity,           \* capacity_slots (> 0, <= MAX_CAPACITY_SLOTS)
    SeqMod,             \* read_ptr / write_ptr modulus (multiple of Capacity, >= 2 * Capacity)
    LayerMod,           \* layer_seq modulus (even >= 4)
    InitPtr,            \* initial read_ptr / write_ptr (set near SeqMod - 1 to test wrap)
    InitLayer,          \* initial layer_seq (set near LayerMod - 1 to test wrap)
    CreditUnit,         \* TRANSACTION_METADATA_MAX_AMOUNT
    MaxCredit,          \* upper bound on total credited metadata space in MC
    NumWriterWaiters,   \* number of writer tasks racing on wait_for_room (>= 1)
    NumReaderWaiters,   \* number of reader tasks racing on wait_for_data (>= 1)
    MaxTx,              \* bounded number of writer transactions in MC
    MaxSeals,           \* bounded number of compaction seals in MC
    MaxAdversaryOps     \* 0 for honest-peer configs, > 0 for adversarial configs

ASSUME Capacity \in Nat /\ Capacity >= 1
ASSUME SeqMod \in Nat /\ SeqMod >= 2 * Capacity /\ (SeqMod % Capacity = 0)
ASSUME LayerMod \in Nat /\ LayerMod >= 4 /\ (LayerMod % 2 = 0)
ASSUME InitPtr \in 0..(SeqMod - 1)
ASSUME InitLayer \in 0..(LayerMod - 1)
ASSUME CreditUnit \in Nat /\ CreditUnit >= 1
ASSUME MaxCredit \in Nat
ASSUME NumWriterWaiters \in Nat /\ NumWriterWaiters >= 1
ASSUME NumReaderWaiters \in Nat /\ NumReaderWaiters >= 1
ASSUME MaxTx \in Nat
ASSUME MaxSeals \in Nat
ASSUME MaxAdversaryOps \in Nat

(* ============================================================================
 * Modular Pointer & Layer Arithmetic (header.rs)
 *
 * SeqMod >= 2 * Capacity disambiguates an empty ring (write = read) from a full
 * ring (SubPtr(write, read) = Capacity), mirroring wrapping u16 pointer math in
 * header.rs. IsNewerLayer uses half-space modular distance (0 < d < LayerMod / 2)
 * so wrapped u32 layer epochs remain well-ordered within half the sequence space.
 * ============================================================================ *)
(* Models header.rs: SharedStateWord bitfields, modular wrapping, and capacity bounds. *)
SaturatingSub(a, b) == IF a >= b THEN a - b ELSE 0
AddPtr(a, b) == (a + b) % SeqMod
SubPtr(a, b) == (a - b + SeqMod) % SeqMod
UsedSlots(readPtr, writePtr) == SubPtr(writePtr, readPtr)
IsFull(readPtr, writePtr) == UsedSlots(readPtr, writePtr) >= Capacity
IsEmpty(readPtr, writePtr) == writePtr = readPtr

AddLayer(a, b) == (a + b) % LayerMod
SubLayer(a, b) == (a - b + LayerMod) % LayerMod
IsNewerLayer(obs, known) ==
    LET d == SubLayer(obs, known)
    IN d > 0 /\ d < (LayerMod \div 2)

EmptySlot == [valid |-> FALSE, seq |-> 0, txId |-> 0, writerLayer |-> 0, reserving |-> FALSE]
EmptySnapshot == [read |-> 0, write |-> 0, layer |-> 0, avail |-> 0]

(* ============================================================================
 * State Variables
 * ============================================================================ *)
VARIABLES
    \* --- Shared VMO header + payload ring (header.rs) ---
    sharedReadPtr,          \* Header read_ptr in 0..(SeqMod - 1); owned by reader CAS
    sharedWritePtr,         \* Header write_ptr in 0..(SeqMod - 1); owned by writer
    sharedLayerSeq,         \* Header layer_seq epoch in 0..(LayerMod - 1); bumped by seal
    availableCredit,        \* Header available_metadata_space (AtomicU64) in bytes/units
    fifoClosed,             \* Header fifo_state CLOSED flag (set on close or tamper)
    slots,                  \* Payload ring array indexed 0..(Capacity - 1) via seq % Capacity

    \* --- Sticky Zircon VMO user signals ---
    readableSignal,         \* ZX_USER_SIGNAL_0 (FIFO_READABLE): ring may have unread items
    writableSignal,         \* ZX_USER_SIGNAL_1 (FIFO_WRITABLE): ring may have free slots
    closedSignal,           \* ZX_USER_SIGNAL_4 (FIFO_CLOSED): FIFO permanently closed

    \* --- Writer local state & mutex (writer.rs) ---
    writerLayerSeq,         \* Writer's cached layer_seq tagged onto outgoing entries
    writerMaxLayerSeq,      \* Ghost high-water mark of writerLayerSeq seen so far
    writerMutexHolder,      \* 0 if unlocked, or waiter ID 1..NumWriterWaiters in wait_for_room
                            \* (mutually exclusive with writerPhase = "WritingSlot")
    writerPhase,            \* Phase of the thread in FifoWriter::write_transaction(&mut self):
                            \* "Idle" | "WritingSlot" (scalar; &mut self holds Mutex)
    writerPendingReserving, \* Whether the in-flight write reserved metadata space
    writerWaiterPhases,     \* Per-task phase array (1..NumWriterWaiters) for
                            \* FifoWriter::wait_for_room: "Idle" | "WillClear" | "Cleared" |
                            \* "Sleeping" (array because waiters drop Mutex<FifoWriter> before
                            \* sleeping on wait_one, so one may sleep while another takes the lock
                            \* to clear/recheck signals)

    \* --- Reader local state & Fxfs consumer state (reader.rs) ---
    readerLastKnownWrite,   \* Reader's locally validated write_ptr cursor
    readerLastKnownLayer,   \* Reader's locally validated layer_seq epoch
    readerLastKnownCredit,  \* Reader's upper bound on remaining available metadata credit
    readerClosed,           \* Reader fail-closed latch; blocks further reads/CAS once TRUE
    fxfsActiveLayer,        \* Layer epoch currently active inside Fxfs consumer
    readerWaiterPhases,     \* Per-task phase array (1..NumReaderWaiters) for
                            \* FifoReader::wait_for_data(&self): "Idle" | "WillClear" | "Cleared" |
                            \* "Sleeping" (array because &self allows multiple concurrent callers
                            \* to clear, recheck, and sleep simultaneously)

    \* --- Reader deferred ReadBatch commit state (reader.rs) ---
    \* `drain_batch_up_to` copies/deserializes slots into an owned `Vec<(u16, T)>`,
    \* while deferring the `read_ptr` advance until `commit_batch` so Fxfs commits
    \* and replenishes `available_metadata_space` before waking writers.
    hasUncommittedBatch,    \* TRUE while Fxfs holds an undropped/uncommitted ReadBatch
    batchOldRead,           \* Batch start pointer (verified == read_ptr on Commit)
    batchNewRead,           \* Batch end pointer (target new read_ptr on Commit)

    \* --- Reader bounded CAS state machine (reader.rs) ---
    readerCasOp,            \* Active mutating FifoReader CAS op (scalar; &mut self serializes):
                            \* "None" | "AddCredit" | "Seal" | "DrainSeal" | "Commit"
    readerCasAttempts,      \* Retry counter for the current CAS loop (aborts past Capacity)
    readerCasSnapshot,      \* Last observed SharedStateWord + availableCredit snapshot
    readerCasArg,           \* Op-specific CAS payload (credit amount, captured write, or new read)
    readerCasExhausted,     \* Ghost flag set TRUE iff any CAS hit the livelock Capacity-retry bound

    \* --- Ghost variables (verification bookkeeping only; absent in Rust) ---
    txCount,                \* Total transactions initiated (bounded by MaxTx in MC)
    drainedCount,           \* Total transactions drained cleanly into ReadBatches
    sealCount,              \* Total compaction seals completed (bounded by MaxSeals in MC)
    adversaryOps,           \* Total adversarial fault injections executed (<= MaxAdversaryOps)
    totalCredited,          \* Cumulative metadata credit added by
                            \* FifoReader::add_available_metadata_space
    totalReservedDrained,   \* Cumulative metadata cost of drained reserving entries
    inFlightReserved,       \* Reserving credit deducted by reserve_metadata_space for transactions
                            \* not yet drained (mid-write or queued in the ring)
    linearizabilityViolation, \* Latched TRUE if an honest drain returns an out-of-layer entry
    orderViolation,         \* Latched TRUE if an honest drain skips/reorders/corrupts seq/txId
    readerTamperAborted     \* Ghost flag set TRUE iff any reader tamper-detection branch aborted

\* Convenience variable tuples for UNCHANGED frame conditions and fairness formulas.
sharedWordVars == <<sharedReadPtr, sharedWritePtr, sharedLayerSeq>>
rwSignalVars == <<readableSignal, writableSignal>>
signalVars == <<rwSignalVars, closedSignal>>
writerStateVars == <<
    writerLayerSeq, writerMaxLayerSeq, writerMutexHolder, writerPhase,
    writerPendingReserving, writerWaiterPhases
>>
readerStateVars == <<
    readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
    readerClosed, fxfsActiveLayer, readerWaiterPhases
>>
readerBatchVars == <<hasUncommittedBatch, batchOldRead, batchNewRead>>
casCoreVars == <<readerCasOp, readerCasAttempts, readerCasSnapshot, readerCasArg>>
casVars == <<casCoreVars, readerCasExhausted>>
tamperFreeGhostVars == <<
    txCount, drainedCount, sealCount, adversaryOps, totalCredited,
    totalReservedDrained, inFlightReserved, linearizabilityViolation, orderViolation
>>
ghostVars == <<tamperFreeGhostVars, readerTamperAborted>>

vars == <<
    sharedWordVars, availableCredit, fifoClosed, slots, signalVars,
    writerStateVars, readerStateVars, readerBatchVars, casVars, ghostVars
>>

(* ============================================================================
 * Predicates & Transition Helpers
 * ============================================================================ *)

\* Snapshot of the packed SharedStateWord fields and matching check for reader CAS loops.
CurrentWord == [read |-> sharedReadPtr, write |-> sharedWritePtr, layer |-> sharedLayerSeq]
SnapshotWord ==
    [read |-> sharedReadPtr, write |-> sharedWritePtr, layer |-> sharedLayerSeq, avail |-> 0]
SnapshotWordMatches ==
    CurrentWord = [
        read |-> readerCasSnapshot.read,
        write |-> readerCasSnapshot.write,
        layer |-> readerCasSnapshot.layer
    ]
AllWriterWaitersIdle == \A w \in 1..NumWriterWaiters : writerWaiterPhases[w] = "Idle"
AllReaderWaitersIdle == \A rw \in 1..NumReaderWaiters : readerWaiterPhases[rw] = "Idle"

\* Pure tamper-detection predicates mirrored in header.rs for commit/seal CAS validation.
TryAdvanceReadPtrValid(word, expectedRead, expectedLayer, newRead) ==
    LET totalPending == SubPtr(word.write, expectedRead)
        consumedPending == SubPtr(newRead, expectedRead)
    IN /\ word.read = expectedRead
       /\ word.layer = expectedLayer
       /\ totalPending <= Capacity
       /\ totalPending >= consumedPending

TrySealLayerValid(word, expectedRead, expectedLayer) ==
    LET pending == SubPtr(word.write, expectedRead)
    IN /\ word.read = expectedRead
       /\ word.layer = expectedLayer
       /\ pending <= Capacity

\* Total reserved-metadata credit consumed across `count` contiguous slots from `startPtr`.
RECURSIVE RangeReservedCount(_, _, _)
RangeReservedCount(startPtr, count, sl) ==
    IF count = 0 THEN 0
    ELSE LET idx == startPtr % Capacity
             inc == IF sl[idx].valid /\ sl[idx].reserving THEN CreditUnit ELSE 0
         IN inc + RangeReservedCount(AddPtr(startPtr, 1), count - 1, sl)

\* TRUE if any drained slot fails strict monotonic seq / contiguous txId ordering.
RangeOrderMismatch(startPtr, count, baseDrained, sl) ==
    \E k \in 0..(count - 1) :
        LET seq == AddPtr(startPtr, k)
            s == sl[seq % Capacity]
        IN ~s.valid \/ s.seq # seq \/ s.txId # (baseDrained + k)

\* TRUE if any drained slot was stamped with a writerLayer outside Fxfs's active layer.
RangeLayerMismatch(startPtr, count, activeLayer, sl) ==
    \E k \in 0..(count - 1) :
        LET seq == AddPtr(startPtr, k)
            s == sl[seq % Capacity]
        IN s.valid /\ s.writerLayer # activeLayer

\* Marks `count` drained payload slots empty starting at `startPtr`.
RECURSIVE ClearSlots(_, _, _)
ClearSlots(sl, startPtr, count) ==
    IF count = 0 THEN sl
    ELSE ClearSlots([sl EXCEPT ![startPtr % Capacity] = EmptySlot], AddPtr(startPtr, 1), count - 1)

\* Latch permanent closed state across reader, shared header, and VMO close signal.
CloseReader ==
    /\ readerClosed' = TRUE
    /\ fifoClosed' = TRUE
    /\ closedSignal' = TRUE

\* Clear active reader CAS machine state after completion or abort.
ResetCas ==
    /\ readerCasOp' = "None"
    /\ readerCasAttempts' = 0
    /\ readerCasSnapshot' = EmptySnapshot
    /\ readerCasArg' = 0

\* Clear pending ReadBatch pointer bounds once handed off to CommitStart or aborted.
ClearBatch ==
    /\ batchOldRead' = 0
    /\ batchNewRead' = 0

\* Expose [startPtr, targetWrite) as an uncommitted ReadBatch, update credit & ghost counters,
\* record any honest-mode FIFO order or layer violation, and clear consumed ring slots.
ApplyDrain(startPtr, targetWrite, count, reservedCost) ==
    /\ readerLastKnownWrite' = targetWrite
    /\ readerLastKnownCredit' = SaturatingSub(readerLastKnownCredit, reservedCost)
    /\ hasUncommittedBatch' = TRUE
    /\ batchOldRead' = startPtr
    /\ batchNewRead' = targetWrite
    /\ drainedCount' = drainedCount + count
    /\ totalReservedDrained' = totalReservedDrained + reservedCost
    /\ inFlightReserved' = SaturatingSub(inFlightReserved, reservedCost)
    /\ linearizabilityViolation' =
           (linearizabilityViolation
            \/ (MaxAdversaryOps = 0 /\ count > 0
                /\ RangeLayerMismatch(startPtr, count, fxfsActiveLayer, slots)))
    /\ orderViolation' =
           (orderViolation
            \/ (MaxAdversaryOps = 0 /\ count > 0
                /\ RangeOrderMismatch(startPtr, count, drainedCount, slots)))
    /\ slots' = ClearSlots(slots, startPtr, count)

(* ============================================================================
 * Initial state
 * ============================================================================ *)
Init ==
    /\ sharedReadPtr = InitPtr
    /\ sharedWritePtr = InitPtr
    /\ sharedLayerSeq = InitLayer
    /\ availableCredit = 0
    /\ fifoClosed = FALSE
    /\ slots = [i \in 0..(Capacity - 1) |-> EmptySlot]
    /\ readableSignal = FALSE
    /\ writableSignal = FALSE
    /\ closedSignal = FALSE
    /\ writerLayerSeq = InitLayer
    /\ writerMaxLayerSeq = InitLayer
    /\ writerMutexHolder = 0
    /\ writerPhase = "Idle"
    /\ writerPendingReserving = FALSE
    /\ writerWaiterPhases = [w \in 1..NumWriterWaiters |-> "Idle"]
    /\ readerLastKnownWrite = InitPtr
    /\ readerLastKnownLayer = InitLayer
    /\ readerLastKnownCredit = 0
    /\ readerClosed = FALSE
    /\ hasUncommittedBatch = FALSE
    /\ batchOldRead = 0
    /\ batchNewRead = 0
    /\ fxfsActiveLayer = InitLayer
    /\ readerWaiterPhases = [rw \in 1..NumReaderWaiters |-> "Idle"]
    /\ readerCasOp = "None"
    /\ readerCasAttempts = 0
    /\ readerCasSnapshot = EmptySnapshot
    /\ readerCasArg = 0
    /\ readerCasExhausted = FALSE
    /\ txCount = 0
    /\ drainedCount = 0
    /\ sealCount = 0
    /\ adversaryOps = 0
    /\ totalCredited = 0
    /\ totalReservedDrained = 0
    /\ inFlightReserved = 0
    /\ linearizabilityViolation = FALSE
    /\ orderViolation = FALSE
    /\ readerTamperAborted = FALSE

(* ============================================================================
 * Honest Writer Actions (writer.rs)
 *
 * `FifoWriter::write_transaction` is split into two steps (`WriterBeginWrite`
 * and `WriterCommitWrite`) because credit reservation happens before writing
 * the slot and advancing `shared_state.write_ptr`, allowing reader drains or
 * adversarial mutations to interleave mid-write.
 * ============================================================================ *)

(* Models entry of FifoWriter::write_transaction through reserve_metadata_space. *)
WriterBeginWrite(reserving) ==
    /\ writerPhase = "Idle"
    /\ writerMutexHolder = 0
    /\ txCount < MaxTx
    /\ ~fifoClosed
    /\ ~IsFull(sharedReadPtr, sharedWritePtr)
    /\ reserving \in BOOLEAN
    /\ (reserving => availableCredit >= CreditUnit)
    /\ writerPhase' = "WritingSlot"
    /\ writerPendingReserving' = reserving
    /\ txCount' = txCount + 1
    /\ availableCredit' = IF reserving THEN availableCredit - CreditUnit ELSE availableCredit
    /\ inFlightReserved' = IF reserving THEN inFlightReserved + CreditUnit ELSE inFlightReserved
    /\ UNCHANGED <<
        sharedWordVars, fifoClosed, slots, signalVars,
        writerLayerSeq, writerMaxLayerSeq, writerMutexHolder, writerWaiterPhases,
        readerStateVars, readerBatchVars, casVars,
        drainedCount, sealCount, adversaryOps, totalCredited, totalReservedDrained,
        linearizabilityViolation, orderViolation, readerTamperAborted
       >>

(*
 * Models slot write + atomic shared_state write_ptr RMW + empty readable signaling.
 * Only refreshes writerLayerSeq forward via IsNewerLayer (stale snapshots never regress),
 * and signals readableSignal iff the ring transitioned from empty to non-empty.
 *)
WriterCommitWrite ==
    /\ writerPhase = "WritingSlot"
    /\ LET oldWrite == sharedWritePtr
           obsLayer == sharedLayerSeq
           oldEmpty == IsEmpty(sharedReadPtr, oldWrite)
           shouldUpdateLayer == IsNewerLayer(obsLayer, writerLayerSeq)
           nextWriterLayer == IF shouldUpdateLayer THEN obsLayer ELSE writerLayerSeq
           nextMaxLayer ==
               IF IsNewerLayer(nextWriterLayer, writerMaxLayerSeq)
               THEN nextWriterLayer
               ELSE writerMaxLayerSeq
       IN /\ slots' = [slots EXCEPT ![oldWrite % Capacity] = [
                 valid |-> TRUE,
                 seq |-> oldWrite,
                 txId |-> txCount - 1,
                 writerLayer |-> nextWriterLayer,
                 reserving |-> writerPendingReserving
             ]]
          /\ sharedWritePtr' = AddPtr(oldWrite, 1)
          /\ writerLayerSeq' = nextWriterLayer
          /\ writerMaxLayerSeq' = nextMaxLayer
          /\ readableSignal' = IF oldEmpty THEN TRUE ELSE readableSignal
          /\ writerPhase' = "Idle"
          /\ writerPendingReserving' = FALSE
    /\ UNCHANGED <<
        sharedReadPtr, sharedLayerSeq, availableCredit, fifoClosed,
        writableSignal, closedSignal, writerMutexHolder, writerWaiterPhases,
        readerStateVars, readerBatchVars, casVars, ghostVars
       >>

(*
 * Models FifoWriter::advance_layer_seq_to receiving an external watch_layers target.
 * Guarded by IsNewerLayer(target, writerLayerSeq) so stale/out-of-order notifications
 * cannot roll back writerLayerSeq.
 *)
WriterAdvanceLayerSeqTo(target) ==
    /\ writerPhase = "Idle"
    /\ writerMutexHolder = 0
    /\ target \in 0..(LayerMod - 1)
    /\ target = sharedLayerSeq \/ IsNewerLayer(sharedLayerSeq, target)
    /\ target # writerLayerSeq
    /\ IsNewerLayer(target, writerLayerSeq)
    /\ writerLayerSeq' = target
    /\ writerMaxLayerSeq' =
           IF IsNewerLayer(target, writerMaxLayerSeq) THEN target ELSE writerMaxLayerSeq
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, signalVars,
        writerMutexHolder, writerPhase, writerPendingReserving, writerWaiterPhases,
        readerStateVars, readerBatchVars, casVars, ghostVars
       >>

(*
 * Sticky FIFO_WRITABLE waiter handshake under writerMutexHolder (FifoWriter::wait_for_room):
 *   1. WriterWaitInitialCheck: lock mutex while full and FIFO open.
 *   2. WriterWaitClear: clear writableSignal under mutex.
 *   3. WriterWaitRecheck: re-check room/close, re-assert writableSignal if room appeared
 *      concurrently (preventing lost wakeups), and release lock.
 *   4. WriterWaitWake: return once writableSignal or closedSignal is observed.
 *)
(*
 * Models FifoWriter::wait_for_room phase 1:
 * check has_room & is_closed under Mutex before clearing.
 *)
WriterWaitInitialCheck(w) ==
    /\ w \in 1..NumWriterWaiters
    /\ writerWaiterPhases[w] = "Idle"
    /\ writerMutexHolder = 0
    /\ writerPhase = "Idle"
    /\ ~fifoClosed
    /\ IsFull(sharedReadPtr, sharedWritePtr)
    /\ writerMutexHolder' = w
    /\ writerWaiterPhases' = [writerWaiterPhases EXCEPT ![w] = "WillClear"]
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, signalVars,
        writerLayerSeq, writerMaxLayerSeq, writerPhase, writerPendingReserving,
        readerStateVars, readerBatchVars, casVars, ghostVars
       >>

(* Models FifoWriter::wait_for_room phase 2: clear writable signal before rechecking. *)
WriterWaitClear(w) ==
    /\ w \in 1..NumWriterWaiters
    /\ writerWaiterPhases[w] = "WillClear"
    /\ writerMutexHolder = w
    /\ writableSignal' = FALSE
    /\ writerWaiterPhases' = [writerWaiterPhases EXCEPT ![w] = "Cleared"]
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, readableSignal, closedSignal,
        writerLayerSeq, writerMaxLayerSeq, writerMutexHolder, writerPhase, writerPendingReserving,
        readerStateVars, readerBatchVars, casVars, ghostVars
       >>

(*
 * Models FifoWriter::wait_for_room phase 3:
 * re-check room/close, optionally re-assert, release lock.
 *)
WriterWaitRecheck(w) ==
    /\ w \in 1..NumWriterWaiters
    /\ writerWaiterPhases[w] = "Cleared"
    /\ writerMutexHolder = w
    /\ writerMutexHolder' = 0
    /\ IF fifoClosed
       THEN /\ writerWaiterPhases' = [writerWaiterPhases EXCEPT ![w] = "Idle"]
            /\ UNCHANGED writableSignal
       ELSE IF ~IsFull(sharedReadPtr, sharedWritePtr)
            THEN /\ writableSignal' = TRUE
                 /\ writerWaiterPhases' = [writerWaiterPhases EXCEPT ![w] = "Idle"]
            ELSE /\ writerWaiterPhases' = [writerWaiterPhases EXCEPT ![w] = "Sleeping"]
                 /\ UNCHANGED writableSignal
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, readableSignal, closedSignal,
        writerLayerSeq, writerMaxLayerSeq, writerPhase, writerPendingReserving,
        readerStateVars, readerBatchVars, casVars, ghostVars
       >>

(* Models return from vmo.wait_one(FIFO_WRITABLE_SIGNAL | FIFO_CLOSED_SIGNAL). *)
WriterWaitWake(w) ==
    /\ w \in 1..NumWriterWaiters
    /\ writerWaiterPhases[w] = "Sleeping"
    /\ (writableSignal \/ closedSignal)
    /\ writerWaiterPhases' = [writerWaiterPhases EXCEPT ![w] = "Idle"]
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, signalVars,
        writerLayerSeq, writerMaxLayerSeq, writerMutexHolder, writerPhase, writerPendingReserving,
        readerStateVars, readerBatchVars, casVars, ghostVars
       >>

(* ============================================================================
 * Reader Actions (reader.rs)
 *
 * Bounded CAS State Machine Pattern (`AddCredit`, `Seal`, `Commit`):
 * Each lock-free RMW loop in FifoReader is decomposed into five discrete moves:
 *   1. *Start         - Snapshot current header/credit (or fail closed if already tampered).
 *   2. *CasSuccess    - Current state still matches snapshot; atomically commit update.
 *   3. *CasRetry      - Concurrent update occurred, invariants still hold, attempts < Capacity;
 *                       refresh snapshot and increment readerCasAttempts.
 *   4. *TamperAbort   - Concurrent update broke invariants (e.g., read_ptr moved or credit
 *                       exceeded readerLastKnownCredit); fail closed immediately.
 *   5. *LivelockAbort - Valid state changed Capacity times without converging (impossible against
 *                       an honest writer since read_ptr is frozen and writer steps <= Capacity);
 *                       fail closed and latch readerCasExhausted = TRUE.
 * ============================================================================ *)

(*
 * Models FifoReader::close() or an external shutdown asserting FIFO_CLOSED_SIGNAL
 * on a duplicated VMO handle: requires `readerCasOp = "None"` (no overlap with in-flight
 * `&mut self` CAS loops), while still permitted while reader waiters are parked so
 * `LivenessReadableWakeup`'s `fifoClosed` wakeup path is exercised.
 *)
ReaderClose ==
    /\ ~readerClosed
    /\ readerCasOp = "None"
    /\ CloseReader
    /\ ResetCas
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, slots, rwSignalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        fxfsActiveLayer, readerWaiterPhases, readerBatchVars, readerCasExhausted, ghostVars
       >>

(* Models FifoReader::add_available_metadata_space bounded CAS loop. *)
ReaderAddCreditStart(amount) ==
    /\ ~readerClosed
    /\ AllReaderWaitersIdle
    /\ readerCasOp = "None"
    /\ amount \in Nat /\ amount >= 1
    /\ totalCredited + amount <= MaxCredit
    /\ IF availableCredit > readerLastKnownCredit
       THEN /\ CloseReader
            /\ readerTamperAborted' = TRUE
            /\ UNCHANGED casCoreVars
       ELSE /\ readerCasOp' = "AddCredit"
            /\ readerCasAttempts' = 0
            /\ readerCasSnapshot' = [EmptySnapshot EXCEPT !.avail = availableCredit]
            /\ readerCasArg' = amount
            /\ UNCHANGED <<readerClosed, fifoClosed, closedSignal, readerTamperAborted>>
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, slots, rwSignalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        fxfsActiveLayer, readerWaiterPhases, readerBatchVars,
        readerCasExhausted, tamperFreeGhostVars
       >>

ReaderAddCreditCasSuccess ==
    /\ ~readerClosed
    /\ readerCasOp = "AddCredit"
    /\ availableCredit = readerCasSnapshot.avail
    /\ availableCredit' = availableCredit + readerCasArg
    /\ readerLastKnownCredit' = readerLastKnownCredit + readerCasArg
    /\ totalCredited' = totalCredited + readerCasArg
    /\ ResetCas
    /\ UNCHANGED <<
        sharedWordVars, fifoClosed, slots, signalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerClosed,
        fxfsActiveLayer, readerWaiterPhases, readerBatchVars, readerCasExhausted,
        txCount, drainedCount, sealCount, adversaryOps, totalReservedDrained,
        inFlightReserved, linearizabilityViolation, orderViolation, readerTamperAborted
       >>

ReaderAddCreditCasRetry ==
    /\ ~readerClosed
    /\ readerCasOp = "AddCredit"
    /\ availableCredit # readerCasSnapshot.avail
    /\ availableCredit <= readerLastKnownCredit
    /\ readerCasAttempts < Capacity
    /\ readerCasSnapshot' = [readerCasSnapshot EXCEPT !.avail = availableCredit]
    /\ readerCasAttempts' = readerCasAttempts + 1
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, signalVars, writerStateVars,
        readerStateVars, readerBatchVars, readerCasOp, readerCasArg, readerCasExhausted, ghostVars
       >>

ReaderAddCreditTamperAbort ==
    /\ ~readerClosed
    /\ readerCasOp = "AddCredit"
    /\ availableCredit # readerCasSnapshot.avail
    /\ availableCredit > readerLastKnownCredit
    /\ CloseReader
    /\ ResetCas
    /\ readerTamperAborted' = TRUE
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, slots, rwSignalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        fxfsActiveLayer, readerWaiterPhases, readerBatchVars,
        readerCasExhausted, tamperFreeGhostVars
       >>

ReaderAddCreditLivelockAbort ==
    /\ ~readerClosed
    /\ readerCasOp = "AddCredit"
    /\ availableCredit # readerCasSnapshot.avail
    /\ availableCredit <= readerLastKnownCredit
    /\ readerCasAttempts >= Capacity
    /\ CloseReader
    /\ ResetCas
    /\ readerCasExhausted' = TRUE
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, slots, rwSignalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        fxfsActiveLayer, readerWaiterPhases, readerBatchVars, ghostVars
       >>

(*
 * Models FifoReader::drain_batch(max_items) + drain_batch_up_to validation.
 * Verifies header pointers/layer match reader-local state, occupancy <= Capacity, and
 * availableCredit <= readerLastKnownCredit - reservedCost before exposing a ReadBatch.
 *)
ReaderDrainBatch(maxItems) ==
    /\ ~readerClosed
    /\ AllReaderWaitersIdle
    /\ readerCasOp = "None"
    /\ ~hasUncommittedBatch
    /\ maxItems \in 1..Capacity
    /\ IF sharedReadPtr # readerLastKnownWrite
          \/ sharedLayerSeq # readerLastKnownLayer
          \/ SubPtr(sharedWritePtr, readerLastKnownWrite) > Capacity
       THEN /\ CloseReader
            /\ readerTamperAborted' = TRUE
            /\ UNCHANGED <<
                slots, readableSignal, readerLastKnownWrite, readerLastKnownCredit,
                readerBatchVars, drainedCount, totalReservedDrained, inFlightReserved,
                linearizabilityViolation, orderViolation
               >>
       ELSE LET pending == SubPtr(sharedWritePtr, readerLastKnownWrite)
            IN /\ pending > 0
               /\ LET count == IF pending < maxItems THEN pending ELSE maxItems
                      startPtr == readerLastKnownWrite
                      targetWrite == AddPtr(startPtr, count)
                      reservedCost == RangeReservedCount(startPtr, count, slots)
                      creditOk ==
                          /\ readerLastKnownCredit >= reservedCost
                          /\ availableCredit <= SaturatingSub(readerLastKnownCredit, reservedCost)
                  IN IF ~creditOk
                     THEN /\ CloseReader
                          /\ readerTamperAborted' = TRUE
                          /\ UNCHANGED <<
                              slots, readableSignal, readerLastKnownWrite, readerLastKnownCredit,
                              readerBatchVars, drainedCount, totalReservedDrained,
                              inFlightReserved, linearizabilityViolation, orderViolation
                             >>
                     ELSE /\ ApplyDrain(startPtr, targetWrite, count, reservedCost)
                          \* Nondeterministically model either a consumer loop clearing sticky
                          \* FIFO_READABLE_SIGNAL while holding an uncommitted ReadBatch (exercising
                          \* `shouldSignalReadable` in `ReaderCommitCasSuccess`), or leaving it set
                          \* across drains (exercising stale-signal clearing in `wait_for_data`).
                          /\ readableSignal' \in {FALSE, readableSignal}
                          /\ UNCHANGED <<
                              readerClosed, fifoClosed, closedSignal, readerTamperAborted
                             >>
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, writableSignal, writerStateVars,
        readerLastKnownLayer, fxfsActiveLayer, readerWaiterPhases, casVars,
        txCount, sealCount, adversaryOps, totalCredited
       >>

(* Models FifoReader::seal_layer_and_drain CAS loop + post-CAS drain_batch_up_to. *)
ReaderSealStart ==
    /\ ~readerClosed
    /\ AllReaderWaitersIdle
    /\ readerCasOp = "None"
    /\ ~hasUncommittedBatch
    /\ sealCount < MaxSeals
    /\ IF ~TrySealLayerValid(CurrentWord, readerLastKnownWrite, readerLastKnownLayer)
       THEN /\ CloseReader
            /\ readerTamperAborted' = TRUE
            /\ UNCHANGED casCoreVars
       ELSE /\ readerCasOp' = "Seal"
            /\ readerCasAttempts' = 0
            /\ readerCasSnapshot' = SnapshotWord
            /\ UNCHANGED <<
                readerClosed, fifoClosed, closedSignal, readerCasArg, readerTamperAborted
               >>
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, slots, rwSignalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        fxfsActiveLayer, readerWaiterPhases, readerBatchVars,
        readerCasExhausted, tamperFreeGhostVars
       >>

ReaderSealCasSuccess ==
    /\ ~readerClosed
    /\ readerCasOp = "Seal"
    /\ SnapshotWordMatches
    /\ LET newLayer == AddLayer(readerLastKnownLayer, 1)
       IN /\ sharedLayerSeq' = newLayer
          /\ readerLastKnownLayer' = newLayer
          /\ readerCasArg' = readerCasSnapshot.write
          /\ readerCasOp' = "DrainSeal"
          /\ readerCasAttempts' = 0
          /\ readerCasSnapshot' = EmptySnapshot
          /\ sealCount' = sealCount + 1
    /\ UNCHANGED <<
        sharedReadPtr, sharedWritePtr, availableCredit, fifoClosed, slots, signalVars,
        writerStateVars, readerLastKnownWrite, readerLastKnownCredit, readerClosed,
        fxfsActiveLayer, readerWaiterPhases, readerBatchVars, readerCasExhausted,
        txCount, drainedCount, adversaryOps, totalCredited, totalReservedDrained,
        inFlightReserved, linearizabilityViolation, orderViolation, readerTamperAborted
       >>

ReaderSealCasRetry ==
    /\ ~readerClosed
    /\ readerCasOp = "Seal"
    /\ ~SnapshotWordMatches
    /\ TrySealLayerValid(CurrentWord, readerLastKnownWrite, readerLastKnownLayer)
    /\ readerCasAttempts < Capacity
    /\ readerCasSnapshot' = SnapshotWord
    /\ readerCasAttempts' = readerCasAttempts + 1
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, signalVars, writerStateVars,
        readerStateVars, readerBatchVars, readerCasOp, readerCasArg, readerCasExhausted, ghostVars
       >>

ReaderSealTamperAbort ==
    /\ ~readerClosed
    /\ readerCasOp = "Seal"
    /\ ~SnapshotWordMatches
    /\ ~TrySealLayerValid(CurrentWord, readerLastKnownWrite, readerLastKnownLayer)
    /\ CloseReader
    /\ ResetCas
    /\ readerTamperAborted' = TRUE
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, slots, rwSignalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        fxfsActiveLayer, readerWaiterPhases, readerBatchVars,
        readerCasExhausted, tamperFreeGhostVars
       >>

ReaderSealLivelockAbort ==
    /\ ~readerClosed
    /\ readerCasOp = "Seal"
    /\ ~SnapshotWordMatches
    /\ TrySealLayerValid(CurrentWord, readerLastKnownWrite, readerLastKnownLayer)
    /\ readerCasAttempts >= Capacity
    /\ CloseReader
    /\ ResetCas
    /\ readerCasExhausted' = TRUE
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, slots, rwSignalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        fxfsActiveLayer, readerWaiterPhases, readerBatchVars, ghostVars
       >>

(*
 * Phase 2 of compaction sealing: drain ALL pre-seal entries up to capturedWrite BEFORE
 * advancing fxfsActiveLayer, so old-layer and new-layer transactions never mix.
 *)
ReaderSealFinishDrain ==
    /\ ~readerClosed
    /\ readerCasOp = "DrainSeal"
    /\ LET startPtr == readerLastKnownWrite
           capturedWrite == readerCasArg
           count == SubPtr(capturedWrite, startPtr)
           reservedCost == RangeReservedCount(startPtr, count, slots)
           creditOk ==
               /\ readerLastKnownCredit >= reservedCost
               /\ availableCredit <= SaturatingSub(readerLastKnownCredit, reservedCost)
       IN /\ ResetCas
          /\ IF ~creditOk
             THEN /\ CloseReader
                  /\ readerTamperAborted' = TRUE
                  /\ UNCHANGED <<
                      slots, readableSignal, readerLastKnownWrite, readerLastKnownCredit,
                      readerBatchVars, fxfsActiveLayer, drainedCount, totalReservedDrained,
                      inFlightReserved, linearizabilityViolation, orderViolation
                     >>
             ELSE /\ ApplyDrain(startPtr, capturedWrite, count, reservedCost)
                  /\ readableSignal' \in {FALSE, readableSignal}
                  /\ fxfsActiveLayer' = readerLastKnownLayer
                  /\ UNCHANGED <<readerClosed, fifoClosed, closedSignal, readerTamperAborted>>
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, writableSignal, writerStateVars,
        readerLastKnownLayer, readerWaiterPhases, readerCasExhausted,
        txCount, sealCount, adversaryOps, totalCredited
       >>

(* Models FifoReader::commit_batch + advance_read_ptr bounded CAS + signal updates. *)
ReaderCommitStart ==
    /\ ~readerClosed
    /\ AllReaderWaitersIdle
    /\ readerCasOp = "None"
    /\ hasUncommittedBatch
    /\ hasUncommittedBatch' = FALSE
    /\ IF ~TryAdvanceReadPtrValid(CurrentWord, batchOldRead, readerLastKnownLayer, batchNewRead)
       THEN /\ CloseReader
            /\ ClearBatch
            /\ readerCasSnapshot' = EmptySnapshot
            /\ readerCasArg' = 0
            /\ readerTamperAborted' = TRUE
            /\ UNCHANGED <<readerCasOp, readerCasAttempts>>
       ELSE /\ readerCasOp' = "Commit"
            /\ readerCasAttempts' = 0
            /\ readerCasSnapshot' = SnapshotWord
            /\ readerCasArg' = batchNewRead
            /\ UNCHANGED <<
                readerClosed, fifoClosed, closedSignal,
                batchOldRead, batchNewRead, readerTamperAborted
               >>
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, slots, rwSignalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        fxfsActiveLayer, readerWaiterPhases, readerCasExhausted, tamperFreeGhostVars
       >>

(*
 * On Commit CAS success: advances sharedReadPtr to batchNewRead, signals writableSignal
 * if releasing >= 1 slot freed a previously full ring, and re-asserts readableSignal
 * whenever unread entries remain.
 *)
ReaderCommitCasSuccess ==
    /\ ~readerClosed
    /\ readerCasOp = "Commit"
    /\ SnapshotWordMatches
    /\ LET consumed == SubPtr(readerCasArg, readerCasSnapshot.read)
           shouldSignalWritable ==
               consumed > 0 /\ IsFull(readerCasSnapshot.read, readerCasSnapshot.write)
           shouldSignalReadable == (readerCasSnapshot.write # readerCasArg)
       IN /\ sharedReadPtr' = readerCasArg
          /\ writableSignal' = IF shouldSignalWritable THEN TRUE ELSE writableSignal
          /\ readableSignal' = IF shouldSignalReadable THEN TRUE ELSE readableSignal
          /\ ResetCas
          /\ ClearBatch
    /\ UNCHANGED <<
        sharedWritePtr, sharedLayerSeq, availableCredit, fifoClosed, slots, closedSignal,
        writerStateVars, readerStateVars, hasUncommittedBatch, readerCasExhausted, ghostVars
       >>

ReaderCommitCasRetry ==
    /\ ~readerClosed
    /\ readerCasOp = "Commit"
    /\ ~SnapshotWordMatches
    /\ TryAdvanceReadPtrValid(CurrentWord, batchOldRead, readerLastKnownLayer, batchNewRead)
    /\ readerCasAttempts < Capacity
    /\ readerCasSnapshot' = SnapshotWord
    /\ readerCasAttempts' = readerCasAttempts + 1
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, signalVars, writerStateVars,
        readerStateVars, readerBatchVars, readerCasOp, readerCasArg, readerCasExhausted, ghostVars
       >>

ReaderCommitTamperAbort ==
    /\ ~readerClosed
    /\ readerCasOp = "Commit"
    /\ ~SnapshotWordMatches
    /\ ~TryAdvanceReadPtrValid(CurrentWord, batchOldRead, readerLastKnownLayer, batchNewRead)
    /\ CloseReader
    /\ ResetCas
    /\ ClearBatch
    /\ readerTamperAborted' = TRUE
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, slots, rwSignalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        fxfsActiveLayer, readerWaiterPhases, hasUncommittedBatch,
        readerCasExhausted, tamperFreeGhostVars
       >>

ReaderCommitLivelockAbort ==
    /\ ~readerClosed
    /\ readerCasOp = "Commit"
    /\ ~SnapshotWordMatches
    /\ TryAdvanceReadPtrValid(CurrentWord, batchOldRead, readerLastKnownLayer, batchNewRead)
    /\ readerCasAttempts >= Capacity
    /\ CloseReader
    /\ ResetCas
    /\ ClearBatch
    /\ readerCasExhausted' = TRUE
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, slots, rwSignalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        fxfsActiveLayer, readerWaiterPhases, hasUncommittedBatch, ghostVars
       >>

(*
 * Models sticky FIFO_READABLE wait handshake (`wait_for_data` / `OnSignals`)
 * across up to `NumReaderWaiters` concurrent `&self` callers: reject waiting while
 * `hasUncommittedBatch` is active (`InvalidBatchState` -- waiting while
 * `sharedReadPtr` lags `sharedWritePtr` could clear `readableSignal` and hang because
 * writers skip signaling when `!IsEmpty`), then clear `readableSignal` and re-check
 * `PendingForReader`, re-asserting `readableSignal` if data arrived concurrently so
 * sibling waiters cannot lose a wakeup. `&mut self` methods (AddCredit, Drain,
 * Seal, Commit) require `AllReaderWaitersIdle`, while `ReaderClose` may still fire
 * while waiters are parked (modeling external `FIFO_CLOSED_SIGNAL` shutdown).
 *)
PendingForReader == SubPtr(sharedWritePtr, readerLastKnownWrite)

ReaderWaitInitialCheck(rw) ==
    /\ rw \in 1..NumReaderWaiters
    /\ readerWaiterPhases[rw] = "Idle"
    /\ ~readerClosed
    /\ readerCasOp = "None"
    /\ ~hasUncommittedBatch
    /\ PendingForReader = 0
    /\ readerWaiterPhases' = [readerWaiterPhases EXCEPT ![rw] = "WillClear"]
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, signalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        readerClosed, fxfsActiveLayer, readerBatchVars, casVars, ghostVars
       >>

ReaderWaitClear(rw) ==
    /\ rw \in 1..NumReaderWaiters
    /\ readerWaiterPhases[rw] = "WillClear"
    /\ readableSignal' = FALSE
    /\ readerWaiterPhases' = [readerWaiterPhases EXCEPT ![rw] = "Cleared"]
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, writableSignal, closedSignal,
        writerStateVars, readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        readerClosed, fxfsActiveLayer, readerBatchVars, casVars, ghostVars
       >>

ReaderWaitRecheck(rw) ==
    /\ rw \in 1..NumReaderWaiters
    /\ readerWaiterPhases[rw] = "Cleared"
    /\ IF PendingForReader > 0
       THEN /\ readableSignal' = TRUE
            /\ readerWaiterPhases' = [readerWaiterPhases EXCEPT ![rw] = "Idle"]
       ELSE /\ readerWaiterPhases' = [readerWaiterPhases EXCEPT ![rw] = "Sleeping"]
            /\ UNCHANGED readableSignal
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, writableSignal, closedSignal,
        writerStateVars, readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        readerClosed, fxfsActiveLayer, readerBatchVars, casVars, ghostVars
       >>

ReaderWaitWake(rw) ==
    /\ rw \in 1..NumReaderWaiters
    /\ readerWaiterPhases[rw] = "Sleeping"
    /\ (readableSignal \/ closedSignal)
    /\ readerWaiterPhases' =
           [readerWaiterPhases EXCEPT
               ![rw] = IF PendingForReader > 0 \/ closedSignal THEN "Idle" ELSE "WillClear"]
    /\ UNCHANGED <<
        sharedWordVars, availableCredit, fifoClosed, slots, signalVars, writerStateVars,
        readerLastKnownWrite, readerLastKnownLayer, readerLastKnownCredit,
        readerClosed, fxfsActiveLayer, readerBatchVars, casVars, ghostVars
       >>

(* ============================================================================
 * Adversarial Peer Actions (active only when MaxAdversaryOps > 0)
 *
 * Simulates a compromised or malicious shared-VMO writer corrupting shared header
 * words, manipulating availableCredit, or injecting unbacked reserving slot writes.
 * ============================================================================ *)

AdversaryTamperSharedTo(nextR, nextW, nextL) ==
    /\ ~readerClosed
    /\ adversaryOps < MaxAdversaryOps
    /\ nextR \in 0..(SeqMod - 1)
    /\ nextW \in 0..(SeqMod - 1)
    /\ nextL \in 0..(LayerMod - 1)
    /\ sharedReadPtr' = nextR
    /\ sharedWritePtr' = nextW
    /\ sharedLayerSeq' = nextL
    /\ adversaryOps' = adversaryOps + 1
    /\ UNCHANGED <<
        availableCredit, fifoClosed, slots, signalVars, writerStateVars,
        readerStateVars, readerBatchVars, casVars,
        txCount, drainedCount, sealCount, totalCredited, totalReservedDrained,
        inFlightReserved, linearizabilityViolation, orderViolation, readerTamperAborted
       >>

(*
 * Bounds adversarial SharedStateWord mutations to 7 representative attack shapes
 * (omitting the no-op equal to CurrentWord) so state exploration remains tractable:
 *   1. Advance write_ptr by 1 past sharedReadPtr        (CAS livelock / premature data)
 *   2. Advance write_ptr to sharedReadPtr + Capacity   (fill ring immediately)
 *   3. Reset write_ptr == sharedReadPtr                (empty/rollback ring)
 *   4. Set write_ptr == readerLastKnownWrite+Capacity+1 (occupancy overflow > Capacity)
 *   5. Corrupt sharedReadPtr (+1)                      (unauthorized consumer advance)
 *   6. Bump sharedLayerSeq (+1)                        (rogue layer change)
 *   7. Roll back sharedLayerSeq (-1)                   (layer epoch regression)
 *)
AdversaryTamperShared ==
    /\ ~readerClosed
    /\ adversaryOps < MaxAdversaryOps
    /\ LET candidates == {
               [read |-> sharedReadPtr, write |-> AddPtr(sharedReadPtr, 1),
                layer |-> sharedLayerSeq],
               [read |-> sharedReadPtr, write |-> AddPtr(sharedReadPtr, Capacity),
                layer |-> sharedLayerSeq],
               [read |-> sharedReadPtr, write |-> sharedReadPtr, layer |-> sharedLayerSeq],
               [read |-> sharedReadPtr,
                write |-> AddPtr(readerLastKnownWrite, Capacity + 1),
                layer |-> sharedLayerSeq],
               [read |-> AddPtr(sharedReadPtr, 1), write |-> sharedWritePtr,
                layer |-> sharedLayerSeq],
               [read |-> sharedReadPtr, write |-> sharedWritePtr,
                layer |-> AddLayer(sharedLayerSeq, 1)],
               [read |-> sharedReadPtr, write |-> sharedWritePtr,
                layer |-> SubLayer(sharedLayerSeq, 1)]
           } \ {CurrentWord}
       IN \E nextWord \in candidates :
              AdversaryTamperSharedTo(nextWord.read, nextWord.write, nextWord.layer)

AdversaryTamperCreditTo(nextCredit) ==
    /\ ~readerClosed
    /\ adversaryOps < MaxAdversaryOps
    /\ nextCredit \in Nat
    /\ availableCredit' = nextCredit
    /\ adversaryOps' = adversaryOps + 1
    /\ UNCHANGED <<
        sharedWordVars, fifoClosed, slots, signalVars, writerStateVars,
        readerStateVars, readerBatchVars, casVars,
        txCount, drainedCount, sealCount, totalCredited, totalReservedDrained,
        inFlightReserved, linearizabilityViolation, orderViolation, readerTamperAborted
       >>

(*
 * Mutate availableCredit within valid bounds (shave -1 or bounce back to
 * readerLastKnownCredit, causing AddCredit CAS retries / livelock abort)
 * or inflate above readerLastKnownCredit (triggering TamperAbort).
 *)
AdversaryTamperCredit ==
    /\ ~readerClosed
    /\ MaxCredit > 0
    /\ adversaryOps < MaxAdversaryOps
    /\ LET shave == IF availableCredit > 0 THEN {availableCredit - 1} ELSE {}
           candidates ==
               (shave \cup {readerLastKnownCredit, readerLastKnownCredit + CreditUnit})
               \ {availableCredit}
       IN \E nextCredit \in candidates : AdversaryTamperCreditTo(nextCredit)

(* Inject a reserving payload slot and advance sharedWritePtr without deducting availableCredit. *)
AdversaryWriteReservingWithoutCredit ==
    /\ ~readerClosed
    /\ adversaryOps < MaxAdversaryOps
    /\ txCount < MaxTx
    /\ ~IsFull(sharedReadPtr, sharedWritePtr)
    /\ LET oldWrite == sharedWritePtr
       IN /\ slots' = [slots EXCEPT ![oldWrite % Capacity] = [
                 valid |-> TRUE,
                 seq |-> oldWrite,
                 txId |-> txCount,
                 writerLayer |-> sharedLayerSeq,
                 reserving |-> TRUE
             ]]
          /\ sharedWritePtr' = AddPtr(oldWrite, 1)
          /\ txCount' = txCount + 1
          /\ adversaryOps' = adversaryOps + 1
    /\ UNCHANGED <<
        sharedReadPtr, sharedLayerSeq, availableCredit, fifoClosed, signalVars,
        writerStateVars, readerStateVars, readerBatchVars, casVars,
        drainedCount, sealCount, totalCredited, totalReservedDrained,
        inFlightReserved, linearizabilityViolation, orderViolation, readerTamperAborted
       >>

(* ============================================================================
 * Next-State Relation & Fairness
 * ============================================================================ *)

(* Explicit terminal stutter once closed and quiescent so TLC does not report false deadlocks. *)
ClosedTerminal ==
    /\ readerClosed
    /\ readerCasOp = "None"
    /\ writerPhase = "Idle"
    /\ AllReaderWaitersIdle
    /\ AllWriterWaitersIdle
    /\ UNCHANGED vars

Next ==
    \/ \E res \in BOOLEAN : WriterBeginWrite(res)
    \/ WriterCommitWrite
    \/ \E target \in 0..(LayerMod - 1) : WriterAdvanceLayerSeqTo(target)
    \/ \E w \in 1..NumWriterWaiters : WriterWaitInitialCheck(w)
    \/ \E w \in 1..NumWriterWaiters : WriterWaitClear(w)
    \/ \E w \in 1..NumWriterWaiters : WriterWaitRecheck(w)
    \/ \E w \in 1..NumWriterWaiters : WriterWaitWake(w)
    \/ ReaderClose
    \/ ReaderAddCreditStart(CreditUnit)
    \/ ReaderAddCreditCasSuccess
    \/ ReaderAddCreditCasRetry
    \/ ReaderAddCreditTamperAbort
    \/ ReaderAddCreditLivelockAbort
    \/ \E count \in 1..Capacity : ReaderDrainBatch(count)
    \/ ReaderSealStart
    \/ ReaderSealCasSuccess
    \/ ReaderSealCasRetry
    \/ ReaderSealTamperAbort
    \/ ReaderSealLivelockAbort
    \/ ReaderSealFinishDrain
    \/ ReaderCommitStart
    \/ ReaderCommitCasSuccess
    \/ ReaderCommitCasRetry
    \/ ReaderCommitTamperAbort
    \/ ReaderCommitLivelockAbort
    \/ \E rw \in 1..NumReaderWaiters : ReaderWaitInitialCheck(rw)
    \/ \E rw \in 1..NumReaderWaiters : ReaderWaitClear(rw)
    \/ \E rw \in 1..NumReaderWaiters : ReaderWaitRecheck(rw)
    \/ \E rw \in 1..NumReaderWaiters : ReaderWaitWake(rw)
    \/ AdversaryTamperShared
    \/ AdversaryTamperCredit
    \/ AdversaryWriteReservingWithoutCredit
    \/ ClosedTerminal

Spec == Init /\ [][Next]_vars

(*
 * Weak fairness for liveness checking (`SpecFair`): any in-flight writer commit,
 * waiter clear/wake step, or reader CAS step that stays enabled eventually runs.
 *)
Fairness ==
    /\ WF_vars(WriterCommitWrite)
    /\ \A w \in 1..NumWriterWaiters : WF_vars(WriterWaitClear(w))
    /\ \A w \in 1..NumWriterWaiters : WF_vars(WriterWaitRecheck(w))
    /\ \A w \in 1..NumWriterWaiters : WF_vars(WriterWaitWake(w))
    /\ \A rw \in 1..NumReaderWaiters : WF_vars(ReaderWaitClear(rw))
    /\ \A rw \in 1..NumReaderWaiters : WF_vars(ReaderWaitRecheck(rw))
    /\ \A rw \in 1..NumReaderWaiters : WF_vars(ReaderWaitWake(rw))
    /\ WF_vars(ReaderAddCreditCasSuccess)
    /\ WF_vars(ReaderAddCreditCasRetry)
    /\ WF_vars(ReaderAddCreditTamperAbort)
    /\ WF_vars(ReaderAddCreditLivelockAbort)
    /\ WF_vars(ReaderSealCasSuccess)
    /\ WF_vars(ReaderSealCasRetry)
    /\ WF_vars(ReaderSealTamperAbort)
    /\ WF_vars(ReaderSealLivelockAbort)
    /\ WF_vars(ReaderSealFinishDrain)
    /\ WF_vars(ReaderCommitStart)
    /\ WF_vars(ReaderCommitCasSuccess)
    /\ WF_vars(ReaderCommitCasRetry)
    /\ WF_vars(ReaderCommitTamperAbort)
    /\ WF_vars(ReaderCommitLivelockAbort)

SpecFair == Spec /\ Fairness

(* ============================================================================
 * Safety Invariants & Liveness Properties
 * ============================================================================ *)

(* Structural well-typedness: every variable stays within its expected domain/range. *)
TypeOK ==
    /\ sharedReadPtr \in 0..(SeqMod - 1)
    /\ sharedWritePtr \in 0..(SeqMod - 1)
    /\ sharedLayerSeq \in 0..(LayerMod - 1)
    /\ availableCredit \in Nat
    /\ fifoClosed \in BOOLEAN
    /\ DOMAIN slots = 0..(Capacity - 1)
    /\ \A i \in 0..(Capacity - 1) :
           /\ slots[i].valid \in BOOLEAN
           /\ slots[i].seq \in 0..(SeqMod - 1)
           /\ slots[i].txId \in Nat
           /\ slots[i].writerLayer \in 0..(LayerMod - 1)
           /\ slots[i].reserving \in BOOLEAN
    /\ readableSignal \in BOOLEAN
    /\ writableSignal \in BOOLEAN
    /\ closedSignal \in BOOLEAN
    /\ writerLayerSeq \in 0..(LayerMod - 1)
    /\ writerMaxLayerSeq \in 0..(LayerMod - 1)
    /\ writerMutexHolder \in 0..NumWriterWaiters
    /\ writerPhase \in {"Idle", "WritingSlot"}
    /\ writerPendingReserving \in BOOLEAN
    /\ \A w \in 1..NumWriterWaiters :
           writerWaiterPhases[w] \in {"Idle", "WillClear", "Cleared", "Sleeping"}
    /\ readerLastKnownWrite \in 0..(SeqMod - 1)
    /\ readerLastKnownLayer \in 0..(LayerMod - 1)
    /\ readerLastKnownCredit \in Nat
    /\ readerClosed \in BOOLEAN
    /\ hasUncommittedBatch \in BOOLEAN
    /\ batchOldRead \in 0..(SeqMod - 1)
    /\ batchNewRead \in 0..(SeqMod - 1)
    /\ fxfsActiveLayer \in 0..(LayerMod - 1)
    /\ \A rw \in 1..NumReaderWaiters :
           readerWaiterPhases[rw] \in {"Idle", "WillClear", "Cleared", "Sleeping"}
    /\ readerCasOp \in {"None", "AddCredit", "Seal", "DrainSeal", "Commit"}
    /\ readerCasAttempts \in Nat
    /\ readerCasSnapshot.read \in 0..(SeqMod - 1)
    /\ readerCasSnapshot.write \in 0..(SeqMod - 1)
    /\ readerCasSnapshot.layer \in 0..(LayerMod - 1)
    /\ readerCasSnapshot.avail \in Nat
    /\ readerCasExhausted \in BOOLEAN
    /\ txCount \in 0..MaxTx
    /\ drainedCount \in Nat
    /\ sealCount \in 0..MaxSeals
    /\ adversaryOps \in 0..MaxAdversaryOps
    /\ totalCredited \in Nat
    /\ totalReservedDrained \in Nat
    /\ inFlightReserved \in Nat
    /\ linearizabilityViolation \in BOOLEAN
    /\ orderViolation \in BOOLEAN
    /\ readerTamperAborted \in BOOLEAN

(*
 * Capacity bound (honest peer): outstanding unread slots in the ring buffer never
 * exceed `Capacity`, ensuring the writer can never wrap around and lap `sharedReadPtr`.
 *)
InvBoundedOccupancy == UsedSlots(sharedReadPtr, sharedWritePtr) <= Capacity

(*
 * Deferred ReadBatch slot retention (honest peer): while Fxfs holds an uncommitted
 * batch (copied/deserialized into owned memory while deferring `read_ptr` so credits
 * are replenished before waking writers) or is committing `batchOldRead -> batchNewRead`,
 * `sharedWritePtr` remains within `Capacity` slots of `batchOldRead` so slots are never
 * reclaimed or overwritten before `commit_batch`.
 *)
InvNoSlotOverwrite ==
    (hasUncommittedBatch \/ readerCasOp = "Commit") =>
        SubPtr(sharedWritePtr, batchOldRead) <= Capacity

(*
 * Strict FIFO ordering (honest peer): every drained transaction is observed in exact
 * write order with contiguous `seq` and `txId` (no silent drops, duplicates, or reordering).
 *)
InvFifoOrder == ~orderViolation

(*
 * Compaction layer linearizability (honest peer): every transaction delivered to Fxfs
 * carries `writerLayer = fxfsActiveLayer`, proving `seal_layer_and_drain` cleanly drains
 * all pre-seal entries before advancing Fxfs's active layer epoch.
 *)
InvCompactionLinearizability == ~linearizabilityViolation

(*
 * Single-batch ownership exclusivity (honest peer): while a drained ReadBatch is live,
 * the writer cannot lap `batchOldRead`, the batch length never exceeds `Capacity`, no reader
 * wait is active (`wait_for_data` rejects uncommitted batches with `InvalidBatchState`),
 * and when idle the reader's local `readerLastKnownWrite` cursor matches `batchNewRead`.
 *)
InvUncommittedBatchExclusivity ==
    hasUncommittedBatch =>
        /\ SubPtr(sharedWritePtr, batchOldRead) <= Capacity
        /\ SubPtr(batchNewRead, batchOldRead) <= Capacity
        /\ AllReaderWaitersIdle
        /\ (readerCasOp = "None" => readerLastKnownWrite = batchNewRead)

(*
 * Sticky readable signal consistency (honest peer): whenever the reader is open,
 * quiescent (no uncommitted batch or in-flight CAS), and unread entries remain,
 * `readableSignal` is asserted. Exercises writer empty->non-empty signaling,
 * `commit_batch`'s `shouldSignalReadable` re-assertion after concurrent writes
 * during an uncommitted batch, and `wait_for_data`'s concurrent-waiter re-assertion.
 *)
InvReadableSignalWhenQuiescent ==
    (~readerClosed /\ ~hasUncommittedBatch /\ readerCasOp = "None"
     /\ AllReaderWaitersIdle /\ PendingForReader > 0)
        => readableSignal

(*
 * Fail-closed consistency (honest & adversarial): checks that closing stays
 * consistent across reader/header/signal latches and that exhausting any CAS
 * retry budget or hitting a tamper-detection abort latches both `readerClosed`
 * and `fifoClosed`.
 *)
InvCloseConsistent ==
    /\ (readerClosed => fifoClosed)
    /\ (fifoClosed => closedSignal)
    /\ (readerCasExhausted => (readerClosed /\ fifoClosed))
    /\ (readerTamperAborted => (readerClosed /\ fifoClosed))

(* Temporal fail-closed monotonicity: once `readerClosed` latches TRUE, it never resets. *)
PropCloseMonotonic == [][readerClosed => readerClosed']_vars

(*
 * Monotonic writer layer epoch (honest & adversarial): `writerLayerSeq` never moves
 * backward behind `writerMaxLayerSeq`, even under stale/out-of-order `watch_layers` calls.
 *)
InvWriterLayerMonotonic ==
    (writerLayerSeq = writerMaxLayerSeq) \/ IsNewerLayer(writerLayerSeq, writerMaxLayerSeq)

(*
 * Global metadata credit conservation (honest & adversarial): total reserving credit
 * drained can never exceed total credit issued by `add_available_metadata_space`, even
 * if a hostile peer shaves `availableCredit` or injects unbacked reserving writes.
 *)
InvCreditConservation == totalReservedDrained <= totalCredited

(*
 * Exact credit conservation equation (honest peer): unspent credit plus in-flight
 * writer reservations always equals granted credit minus drained cost (no leaks or overuse).
 *)
InvCreditExactHonest == availableCredit + inFlightReserved = totalCredited - totalReservedDrained

(*
 * Bounded CAS termination (honest & adversarial): every reader CAS loop stops within
 * at most `Capacity` retries, guaranteeing lock-free termination without infinite spinning.
 *)
InvReaderCasBounded == readerCasAttempts <= Capacity

(*
 * No false livelock aborts (honest peer): an honest concurrent writer can never push a
 * reader CAS loop past `Capacity` retries, proving `reader.rs`'s retry limit is always safe.
 *)
InvHonestNeverExhaustsCas == ~readerCasExhausted

(*
 * No false tamper aborts (honest peer): honest concurrent execution never triggers any
 * reader tamper-detection abort branch (`AddCredit`, `Drain`, `Seal`, or `Commit`).
 *)
InvHonestNeverTamperAborts == ~readerTamperAborted

(*
 * Adversarial batch containment (adversarial peer): while the reader stays open,
 * any exposed ReadBatch spans at most `Capacity` slots.
 *)
InvAdversarialBatchIsolation ==
    (~readerClosed /\ hasUncommittedBatch) => SubPtr(batchNewRead, batchOldRead) <= Capacity

(*
 * Adversarial fail-closed tamper-detection action safety (AdversarialPeer.cfg,
 * AdversarialCommitCas.cfg): asserts on every transition that the reader NEVER
 * commits an `availableCredit`, `sharedLayerSeq`, or `sharedReadPtr` update, nor exposes
 * a `ReadBatch`, when shared memory violated the expected reader-side invariants.
 *)
AdversarialReaderStepSafe ==
    \* 1. `AddCredit` never commits over an inflated `availableCredit` (> readerLastKnownCredit).
    /\ (totalCredited' > totalCredited =>
            /\ availableCredit <= readerLastKnownCredit
            /\ availableCredit' <= readerLastKnownCredit')
    \* 2. `DrainBatch` / `SealFinishDrain` never exposes a batch if peer failed to deduct
    \*    reserving credit (`availableCredit > readerLastKnownCredit'`) or (on non-seal drain)
    \*    if shared header pointers/layer/occupancy were tampered.
    /\ ((hasUncommittedBatch' /\ ~hasUncommittedBatch) =>
            /\ availableCredit <= readerLastKnownCredit'
            /\ SubPtr(batchNewRead', batchOldRead') <= Capacity
            /\ (readerCasOp = "None" =>
                    /\ sharedReadPtr = readerLastKnownWrite
                    /\ sharedLayerSeq = readerLastKnownLayer
                    /\ SubPtr(sharedWritePtr, readerLastKnownWrite) <= Capacity))
    \* 3. `Seal` CAS never bumps `sharedLayerSeq` over tampered read_ptr/layer/occupancy.
    /\ ((readerCasOp = "Seal" /\ readerCasOp' = "DrainSeal") =>
            /\ sharedReadPtr = readerLastKnownWrite
            /\ sharedLayerSeq = readerLastKnownLayer
            /\ SubPtr(sharedWritePtr, readerLastKnownWrite) <= Capacity)
    \* 4. `Commit` CAS never advances `sharedReadPtr` over tampered read_ptr/layer/occupancy
    \*    or a write_ptr rolled back behind `batchNewRead`.
    /\ ((readerCasOp = "Commit" /\ readerCasOp' = "None" /\ ~readerClosed') =>
            /\ sharedReadPtr = batchOldRead
            /\ sharedLayerSeq = readerLastKnownLayer
            /\ SubPtr(sharedWritePtr, batchOldRead) <= Capacity
            /\ SubPtr(sharedWritePtr, batchOldRead) >= SubPtr(batchNewRead, batchOldRead))

PropAdversarialTamperSafety == [][AdversarialReaderStepSafe]_vars

(* Composite honest-peer safety invariant (TransactionFifo.cfg, TransactionFifoSafetyLarge.cfg). *)
InvHonestSafety ==
    /\ TypeOK
    /\ InvBoundedOccupancy
    /\ InvNoSlotOverwrite
    /\ InvFifoOrder
    /\ InvCompactionLinearizability
    /\ InvUncommittedBatchExclusivity
    /\ InvReadableSignalWhenQuiescent
    /\ InvCloseConsistent
    /\ InvWriterLayerMonotonic
    /\ InvCreditConservation
    /\ InvCreditExactHonest
    /\ InvReaderCasBounded
    /\ InvHonestNeverExhaustsCas
    /\ InvHonestNeverTamperAborts

(* Composite adversarial-peer safety invariant (AdversarialPeer.cfg, AdversarialCommitCas.cfg). *)
InvAdversarialSafety ==
    /\ TypeOK
    /\ InvCloseConsistent
    /\ InvWriterLayerMonotonic
    /\ InvCreditConservation
    /\ InvReaderCasBounded
    /\ InvAdversarialBatchIsolation

(*
 * Temporal liveness properties (checked under `SpecFair` in TransactionFifo.cfg):
 *)

(*
 * No lost reader wakeup: every sleeping `wait_for_data` caller with pending data
 * or a closed FIFO eventually wakes (covering concurrent waiters racing on
 * `FIFO_READABLE_SIGNAL` clear/recheck and external close signals).
 *)
LivenessReadableWakeup ==
    \A rw \in 1..NumReaderWaiters :
        (readerWaiterPhases[rw] = "Sleeping" /\ (PendingForReader > 0 \/ fifoClosed))
            ~> (readerWaiterPhases[rw] = "Idle")

(*
 * No lost writer wakeup: a sleeping writer waiter when room exists eventually wakes
 * (unless another concurrent writer fills the ring first or the FIFO closes).
 *)
LivenessWritableWakeup ==
    \A w \in 1..NumWriterWaiters :
        (writerWaiterPhases[w] = "Sleeping" /\ ~IsFull(sharedReadPtr, sharedWritePtr))
            ~> (writerWaiterPhases[w] = "Idle"
                \/ IsFull(sharedReadPtr, sharedWritePtr)
                \/ fifoClosed)

(* Shutdown wakeup: once the FIFO closes, every sleeping writer waiter eventually wakes. *)
LivenessCloseWakesWaiters ==
    \A w \in 1..NumWriterWaiters :
        (writerWaiterPhases[w] = "Sleeping" /\ fifoClosed) ~> (writerWaiterPhases[w] = "Idle")

(* Lock-free CAS progress: every started reader CAS op eventually completes or fails closed. *)
LivenessReaderCasTerminates ==
    (readerCasOp # "None") ~> (readerCasOp = "None")

=============================================================================
