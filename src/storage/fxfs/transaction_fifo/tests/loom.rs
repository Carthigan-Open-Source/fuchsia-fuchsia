// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Exhaustive weak-memory concurrency verification for [`FifoWriter`] and [`FifoReader`] under
//! Loom (`--cfg=loom`).
//!
//! Causality testing rule: `MockVmo` coordinates all signal bits behind a single
//! `loom::sync::Mutex`, so any `vmo.signal()` call introduces Acquire/Release synchronization.
//! Tests verifying header atomic memory ordering (the first six signal-free tests and adversarial
//! CAS tests) must NOT invoke `vmo.signal()` on the consumer side prior to the atomic load under
//! test, keeping weak-memory causality checks strictly decoupled from signal wakeup-liveness
//! tests.

use loom::sync::Arc;
use serde::{Deserialize, Serialize};
use std::sync::Arc as StdArc;
use std::sync::atomic::{AtomicBool as StdAtomicBool, Ordering};
use transaction_fifo::{
    CommitResult, FIFO_CLOSED_SIGNAL, FIFO_READABLE_SIGNAL, FIFO_STATE_CLOSED, FifoError,
    FifoReader, FifoWriter, Mutex, ReservationBacked, SharedStateWord, Signals,
    TRANSACTION_METADATA_MAX_AMOUNT, Vmo,
};

const SLOT_SIZE: usize = 64;
const THREAD_STACK_SIZE: usize = 128 * 1024;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct LoomTx {
    id: u64,
    reserving: bool,
}

impl ReservationBacked for LoomTx {
    fn needs_reservation(&self) -> bool {
        self.reserving
    }
}

fn loom_spawn<F, T>(f: F) -> loom::thread::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    loom::thread::Builder::new().stack_size(THREAD_STACK_SIZE).spawn(f).unwrap()
}

/// Runs `f` under Loom with a custom `THREAD_STACK_SIZE`.
///
/// Loom runs Thread 0 with a small default coroutine stack that overflows under Fxfs FIFO
/// serialization buffers, so we trampoline into one wrapper thread (`THREAD_STACK_SIZE`). This
/// consumes 1 of Loom's `MAX_THREADS = 5` slots (2 total with Thread 0), leaving at most 3 child
/// `loom_spawn` threads per test.
fn loom_model<F>(preemption_bound: Option<usize>, f: F)
where
    F: Fn() + Sync + Send + 'static,
{
    let f = StdArc::new(f);
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = preemption_bound;
    builder.check(move || {
        let f = StdArc::clone(&f);
        loom_spawn(move || f()).join().unwrap();
    });
}

fn create_pair(
    capacity_slots: u32,
    initial_credit: u64,
) -> (Vmo, FifoWriter<LoomTx>, FifoReader<LoomTx>) {
    let vmo = Vmo::create_for_loom(capacity_slots, SLOT_SIZE);
    let mut reader = FifoReader::new(vmo.duplicate(), capacity_slots).unwrap();
    reader.set_available_metadata_space(initial_credit);
    let writer = FifoWriter::new(vmo.duplicate(), capacity_slots).unwrap();
    (vmo, writer, reader)
}

#[test]
fn loom_write_to_drain_slot_and_credit_causality() {
    let saw_drained_concurrently = StdArc::new(StdAtomicBool::new(false));
    let saw_empty = StdArc::new(StdAtomicBool::new(false));
    let saw_drained_ref = StdArc::clone(&saw_drained_concurrently);
    let saw_empty_ref = StdArc::clone(&saw_empty);

    loom_model(None, move || {
        let (_vmo, mut writer, mut reader) = create_pair(1, TRANSACTION_METADATA_MAX_AMOUNT);
        let tx0 = LoomTx { id: 42, reserving: true };
        let drained_flag = StdArc::clone(&saw_drained_ref);
        let empty_flag = StdArc::clone(&saw_empty_ref);

        let r = loom_spawn(move || {
            let drained = match reader.drain_batch(1).unwrap() {
                Some(mut batch) => {
                    drained_flag.store(true, Ordering::Relaxed);
                    let items: Vec<_> = batch.drain().collect();
                    reader.commit_batch(batch).unwrap();
                    items
                }
                None => {
                    empty_flag.store(true, Ordering::Relaxed);
                    Vec::new()
                }
            };
            (reader, drained)
        });

        writer.write_transaction(&tx0).unwrap();

        let (mut reader, mut drained) = r.join().unwrap();
        if drained.is_empty() {
            let mut batch =
                reader.drain_batch(1).unwrap().expect("write must be visible after join");
            drained = batch.drain().collect();
            reader.commit_batch(batch).unwrap();
        }

        assert_eq!(drained, vec![(0, tx0)]);
        assert_eq!(reader.last_known_available_metadata_space(), 0);
        assert_eq!(writer.available_metadata_space(), 0);
    });

    assert!(saw_drained_concurrently.load(Ordering::Relaxed));
    assert!(saw_empty.load(Ordering::Relaxed));
}

#[test]
fn loom_drain_commit_to_wraparound_write_causality() {
    let saw_ok_concurrently = StdArc::new(StdAtomicBool::new(false));
    let saw_full = StdArc::new(StdAtomicBool::new(false));
    let saw_ok_ref = StdArc::clone(&saw_ok_concurrently);
    let saw_full_ref = StdArc::clone(&saw_full);

    loom_model(None, move || {
        let (_vmo, mut writer, mut reader) = create_pair(1, TRANSACTION_METADATA_MAX_AMOUNT);
        let tx0 = LoomTx { id: 1, reserving: true };
        let tx1 = LoomTx { id: 2, reserving: true };
        writer.write_transaction(&tx0).unwrap();

        let w = loom_spawn(move || {
            let res = writer.write_transaction(&tx1);
            (writer, res)
        });

        let mut batch = reader.drain_batch(1).unwrap().unwrap();
        let items: Vec<_> = batch.drain().collect();
        assert_eq!(items, vec![(0, tx0)]);
        reader.add_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT).unwrap();
        reader.commit_batch(batch).unwrap();

        let (mut writer, write_res) = w.join().unwrap();
        match write_res {
            Err(FifoError::Full) => {
                saw_full_ref.store(true, Ordering::Relaxed);
                let c = writer.write_transaction(&tx1).unwrap();
                assert_eq!(c.tx_seq, 1);
            }
            Ok(c) => {
                saw_ok_ref.store(true, Ordering::Relaxed);
                assert_eq!(c.tx_seq, 1);
            }
            Err(other) => panic!("unexpected error across wrap-around: {other:?}"),
        }

        let mut batch = reader.drain_batch(1).unwrap().unwrap();
        let items: Vec<_> = batch.drain().collect();
        assert_eq!(items, vec![(1, tx1)]);
        reader.commit_batch(batch).unwrap();
    });

    assert!(saw_ok_concurrently.load(Ordering::Relaxed));
    assert!(saw_full.load(Ordering::Relaxed));
}

#[test]
fn loom_deferred_read_batch_protects_slot_and_reasserts_signals() {
    let saw_ok_concurrently = StdArc::new(StdAtomicBool::new(false));
    let saw_full = StdArc::new(StdAtomicBool::new(false));
    let saw_ok_ref = StdArc::clone(&saw_ok_concurrently);
    let saw_full_ref = StdArc::clone(&saw_full);

    loom_model(None, move || {
        let unit = TRANSACTION_METADATA_MAX_AMOUNT;
        let (vmo, mut writer, mut reader) = create_pair(2, unit);
        let tx0 = LoomTx { id: 10, reserving: true };
        let tx1 = LoomTx { id: 11, reserving: false };
        let tx2 = LoomTx { id: 12, reserving: true };
        writer.write_transaction(&tx0).unwrap();
        vmo.signal(FIFO_READABLE_SIGNAL, Signals::empty()).unwrap();

        let w = loom_spawn(move || {
            let c1 = writer.write_transaction(&tx1).unwrap();
            assert_eq!(c1.tx_seq, 1);
            let res2 = writer.write_transaction(&tx2);
            (writer, res2)
        });

        let mut batch0 = reader.drain_batch(1).unwrap().unwrap();
        let items: Vec<_> = batch0.drain().collect();
        assert_eq!(items, vec![(0, tx0)]);
        reader.add_available_metadata_space(unit).unwrap();
        reader.commit_batch(batch0).unwrap();

        let (mut writer, write_res) = w.join().unwrap();
        assert!(vmo.observed_signals().contains(FIFO_READABLE_SIGNAL));

        match write_res {
            Err(FifoError::Full) => {
                saw_full_ref.store(true, Ordering::Relaxed);
                let c = writer.write_transaction(&tx2).unwrap();
                assert_eq!(c.tx_seq, 2);
            }
            Ok(c) => {
                saw_ok_ref.store(true, Ordering::Relaxed);
                assert_eq!(c.tx_seq, 2);
            }
            Err(other) => panic!("unexpected writer error: {other:?}"),
        }

        let mut rest = reader.drain_batch(2).unwrap().unwrap();
        let items: Vec<_> = rest.drain().collect();
        assert_eq!(items, vec![(1, tx1), (2, tx2)]);
        reader.commit_batch(rest).unwrap();
    });

    assert!(saw_ok_concurrently.load(Ordering::Relaxed));
    assert!(saw_full.load(Ordering::Relaxed));
}

#[test]
fn loom_seal_layer_linearizability_and_causality() {
    let saw_before_seal = StdArc::new(StdAtomicBool::new(false));
    let saw_after_seal = StdArc::new(StdAtomicBool::new(false));
    let before_ref = StdArc::clone(&saw_before_seal);
    let after_ref = StdArc::clone(&saw_after_seal);

    loom_model(None, move || {
        let unit = TRANSACTION_METADATA_MAX_AMOUNT;
        let (_vmo, mut writer, mut reader) = create_pair(1, unit);
        let tx0 = LoomTx { id: 100, reserving: true };

        let w = loom_spawn(move || writer.write_transaction(&tx0).unwrap());

        let (new_layer, mut batch0) = reader.seal_layer_and_drain().unwrap();
        assert_eq!(new_layer, 1);
        let drained0: Vec<_> = batch0.drain().collect();
        if !drained0.is_empty() {
            let credit_back = (drained0.len() as u64) * unit;
            reader.add_available_metadata_space(credit_back).unwrap();
        }
        reader.commit_batch(batch0).unwrap();

        let commit_res: CommitResult = w.join().unwrap();
        assert_eq!(commit_res.tx_seq, 0);

        let drained1 = match reader.drain_batch(1).unwrap() {
            Some(mut b) => {
                let items: Vec<_> = b.drain().collect();
                reader.commit_batch(b).unwrap();
                items
            }
            None => Vec::new(),
        };

        if let Some(observed_layer) = commit_res.new_layer_seq {
            after_ref.store(true, Ordering::Relaxed);
            assert_eq!(observed_layer, 1);
            assert_eq!(commit_res.layers_sealed, 1);
            assert!(drained0.is_empty());
            assert_eq!(drained1, vec![(0, tx0)]);
        } else {
            before_ref.store(true, Ordering::Relaxed);
            assert_eq!(commit_res.layers_sealed, 0);
            assert_eq!(drained0, vec![(0, tx0)]);
            assert!(drained1.is_empty());
        }
    });

    assert!(saw_before_seal.load(Ordering::Relaxed));
    assert!(saw_after_seal.load(Ordering::Relaxed));
}

#[test]
fn loom_concurrent_credit_reserve_and_replenish() {
    let saw_second_ok = StdArc::new(StdAtomicBool::new(false));
    let saw_second_nospace = StdArc::new(StdAtomicBool::new(false));
    let ok_ref = StdArc::clone(&saw_second_ok);
    let nospace_ref = StdArc::clone(&saw_second_nospace);

    loom_model(None, move || {
        let unit = TRANSACTION_METADATA_MAX_AMOUNT;
        let (_vmo, mut writer, mut reader) = create_pair(2, unit);
        let tx0 = LoomTx { id: 1, reserving: true };
        let tx1 = LoomTx { id: 2, reserving: true };

        let w = loom_spawn(move || {
            writer.write_transaction(&tx0).unwrap();
            let second = writer.write_transaction(&tx1);
            (writer, second)
        });

        let new_avail = reader.add_available_metadata_space(unit).unwrap();
        assert!(new_avail == unit || new_avail == 2 * unit);

        let (writer, second) = w.join().unwrap();
        let consumed = match second {
            Ok(c) => {
                ok_ref.store(true, Ordering::Relaxed);
                assert_eq!(c.tx_seq, 1);
                2u64
            }
            Err(FifoError::NoSpace) => {
                nospace_ref.store(true, Ordering::Relaxed);
                1u64
            }
            Err(other) => panic!("unexpected second write error: {other:?}"),
        };

        let expected_avail = 2 * unit - consumed * unit;
        assert_eq!(writer.available_metadata_space(), expected_avail);
        assert_eq!(reader.last_known_available_metadata_space(), 2 * unit);

        let mut batch = reader.drain_batch(2).unwrap().unwrap();
        let items: Vec<_> = batch.drain().collect();
        assert_eq!(items.len(), consumed as usize);
        reader.commit_batch(batch).unwrap();
    });

    assert!(saw_second_ok.load(Ordering::Relaxed));
    assert!(saw_second_nospace.load(Ordering::Relaxed));
}

#[test]
fn loom_close_races_with_write_transaction() {
    let saw_ok = StdArc::new(StdAtomicBool::new(false));
    let saw_full = StdArc::new(StdAtomicBool::new(false));
    let saw_bad_state = StdArc::new(StdAtomicBool::new(false));
    let ok_ref = StdArc::clone(&saw_ok);
    let full_ref = StdArc::clone(&saw_full);
    let bad_state_ref = StdArc::clone(&saw_bad_state);

    loom_model(None, move || {
        let unit = TRANSACTION_METADATA_MAX_AMOUNT;
        let (_vmo, mut writer, mut reader) = create_pair(1, unit);
        let tx0 = LoomTx { id: 1, reserving: true };
        let tx1 = LoomTx { id: 2, reserving: true };
        writer.write_transaction(&tx0).unwrap();

        let w = loom_spawn(move || {
            let res = writer.write_transaction(&tx1);
            (writer, res)
        });

        let mut batch = reader.drain_batch(1).unwrap().unwrap();
        let items: Vec<_> = batch.drain().collect();
        assert_eq!(items, vec![(0, tx0)]);
        reader.add_available_metadata_space(unit).unwrap();
        reader.commit_batch(batch).unwrap();
        reader.close();

        let (mut writer, write_res) = w.join().unwrap();
        assert!(reader.is_closed());
        assert!(writer.is_closed());

        match write_res {
            Ok(c) => {
                ok_ref.store(true, Ordering::Relaxed);
                assert_eq!(c.tx_seq, 1);
            }
            Err(FifoError::Full) => {
                full_ref.store(true, Ordering::Relaxed);
            }
            Err(FifoError::BadState) => {
                bad_state_ref.store(true, Ordering::Relaxed);
            }
            Err(other) => panic!("unexpected write result racing with close: {other:?}"),
        }

        assert_eq!(writer.write_transaction(&tx1), Err(FifoError::BadState));
    });

    assert!(saw_ok.load(Ordering::Relaxed));
    assert!(saw_full.load(Ordering::Relaxed));
    assert!(saw_bad_state.load(Ordering::Relaxed));
}

#[test]
fn loom_wait_for_room_wakes_on_close() {
    let saw_blocking_wait = StdArc::new(StdAtomicBool::new(false));
    let wait_ref = StdArc::clone(&saw_blocking_wait);

    loom_model(None, move || {
        let unit = TRANSACTION_METADATA_MAX_AMOUNT;
        let (vmo, mut writer, mut reader) = create_pair(1, unit);
        writer.write_transaction(&LoomTx { id: 1, reserving: true }).unwrap();
        let writer = Arc::new(Mutex::new(writer));
        let writer_wait = Arc::clone(&writer);

        let w = loom_spawn(move || FifoWriter::wait_for_room(&writer_wait));
        reader.close();

        assert_eq!(w.join().unwrap(), Err(FifoError::BadState));
        assert!(vmo.observed_signals().contains(FIFO_CLOSED_SIGNAL));
        if vmo.blocking_wait_count() > 0 {
            wait_ref.store(true, Ordering::Relaxed);
        }
    });

    assert!(saw_blocking_wait.load(Ordering::Relaxed));
}

#[test]
fn loom_wait_for_room_dual_waiters_wakeup() {
    let saw_blocking_wait = StdArc::new(StdAtomicBool::new(false));
    let wait_ref = StdArc::clone(&saw_blocking_wait);

    // Run `w1` on the main thread and spawn `reader` (signaler) + `w2` to keep the 2-preemption
    // Zircon dual-waiter lost-wakeup race well within `preemption_bound = Some(3)`.
    loom_model(Some(3), move || {
        let unit = TRANSACTION_METADATA_MAX_AMOUNT;
        let (vmo, mut writer, mut reader) = create_pair(1, unit);
        let tx0 = LoomTx { id: 1, reserving: true };
        let tx1 = LoomTx { id: 2, reserving: true };
        writer.write_transaction(&tx0).unwrap();

        let writer = Arc::new(Mutex::new(writer));
        let w1_ref = Arc::clone(&writer);
        let w2_ref = Arc::clone(&writer);

        let w2 = loom_spawn(move || FifoWriter::wait_for_room(&w2_ref));
        let r = loom_spawn(move || {
            let mut batch = reader.drain_batch(1).unwrap().unwrap();
            let items: Vec<_> = batch.drain().collect();
            assert_eq!(items, vec![(0, tx0)]);
            reader.add_available_metadata_space(unit).unwrap();
            reader.commit_batch(batch).unwrap();
        });

        FifoWriter::wait_for_room(&w1_ref).unwrap();
        w2.join().unwrap().unwrap();
        r.join().unwrap();

        if vmo.blocking_wait_count() > 0 {
            wait_ref.store(true, Ordering::Relaxed);
        }

        let c = writer.lock().write_transaction(&tx1).unwrap();
        assert_eq!(c.tx_seq, 1);
    });

    assert!(saw_blocking_wait.load(Ordering::Relaxed));
}

#[test]
fn loom_wait_for_data_concurrent_readers_wakeup() {
    let saw_blocking_wait = StdArc::new(StdAtomicBool::new(false));
    let wait_ref = StdArc::clone(&saw_blocking_wait);

    // Run `r1` on the main thread and spawn `writer` (signaler) + `r2` to keep the 2-preemption
    // dual-reader lost-wakeup race well within `preemption_bound = Some(3)`.
    loom_model(Some(3), move || {
        let unit = TRANSACTION_METADATA_MAX_AMOUNT;
        let (vmo, mut writer, reader) = create_pair(1, unit);
        let tx0 = LoomTx { id: 7, reserving: true };
        let reader = Arc::new(reader);
        let r1 = Arc::clone(&reader);
        let r2 = Arc::clone(&reader);

        let t2 = loom_spawn(move || loom::future::block_on(r2.wait_for_data()));
        let w = loom_spawn(move || writer.write_transaction(&tx0).unwrap());

        loom::future::block_on(r1.wait_for_data()).unwrap();
        t2.join().unwrap().unwrap();
        w.join().unwrap();

        if vmo.blocking_wait_count() > 0 {
            wait_ref.store(true, Ordering::Relaxed);
        }
        assert_eq!(reader.pending_transactions_count(), 1);
    });

    assert!(saw_blocking_wait.load(Ordering::Relaxed));
}

#[test]
fn loom_drain_batch_if_any_match_and_wraparound() {
    let saw_drained_concurrently = StdArc::new(StdAtomicBool::new(false));
    let saw_empty = StdArc::new(StdAtomicBool::new(false));
    let saw_ok_concurrently = StdArc::new(StdAtomicBool::new(false));
    let saw_full = StdArc::new(StdAtomicBool::new(false));
    let drained_ref = StdArc::clone(&saw_drained_concurrently);
    let empty_ref = StdArc::clone(&saw_empty);
    let ok_ref = StdArc::clone(&saw_ok_concurrently);
    let full_ref = StdArc::clone(&saw_full);

    loom_model(None, move || {
        let unit = TRANSACTION_METADATA_MAX_AMOUNT;
        let (_vmo, mut writer, mut reader) = create_pair(1, 2 * unit);
        let tx0 = LoomTx { id: 42, reserving: true };
        let tx1 = LoomTx { id: 43, reserving: true };
        let drained_flag = StdArc::clone(&drained_ref);
        let empty_flag = StdArc::clone(&empty_ref);

        let r = loom_spawn(move || {
            let drained = match reader.drain_batch_if_any_match(1, |tx| tx.id == tx0.id).unwrap() {
                Some(mut batch) => {
                    drained_flag.store(true, Ordering::Relaxed);
                    let items: Vec<_> = batch.drain().collect();
                    assert_eq!(items, vec![(0, tx0)]);
                    reader.commit_batch(batch).unwrap();
                    true
                }
                None => {
                    empty_flag.store(true, Ordering::Relaxed);
                    false
                }
            };
            (reader, drained)
        });

        let c0 = writer.write_transaction(&tx0).unwrap();
        assert_eq!(c0.tx_seq, 0);
        let write_res = writer.write_transaction(&tx1);

        let (mut reader, drained_tx0) = r.join().unwrap();
        if !drained_tx0 {
            assert!(matches!(write_res, Err(FifoError::Full)));
            let mut batch = reader
                .drain_batch_if_any_match(1, |tx| tx.id == tx0.id)
                .unwrap()
                .expect("tx0 must be visible after join");
            let items: Vec<_> = batch.drain().collect();
            assert_eq!(items, vec![(0, tx0)]);
            reader.commit_batch(batch).unwrap();
            let c = writer.write_transaction(&tx1).unwrap();
            assert_eq!(c.tx_seq, 1);
        } else {
            match write_res {
                Err(FifoError::Full) => {
                    full_ref.store(true, Ordering::Relaxed);
                    let c = writer.write_transaction(&tx1).unwrap();
                    assert_eq!(c.tx_seq, 1);
                }
                Ok(c) => {
                    ok_ref.store(true, Ordering::Relaxed);
                    assert_eq!(c.tx_seq, 1);
                }
                Err(other) => panic!("unexpected wrap-around write error: {other:?}"),
            }
        }

        assert!(reader.drain_batch_if_any_match(1, |tx| tx.id == 999).unwrap().is_none());
        let mut rest = reader.drain_batch_if_any_match(1, |tx| tx.id == tx1.id).unwrap().unwrap();
        let rest_items: Vec<_> = rest.drain().collect();
        assert_eq!(rest_items, vec![(1, tx1)]);
        reader.commit_batch(rest).unwrap();
    });

    assert!(saw_drained_concurrently.load(Ordering::Relaxed));
    assert!(saw_empty.load(Ordering::Relaxed));
    assert!(saw_ok_concurrently.load(Ordering::Relaxed));
    assert!(saw_full.load(Ordering::Relaxed));
}

#[test]
fn loom_wait_for_data_wakes_on_close_and_write_race() {
    let saw_blocking_wait = StdArc::new(StdAtomicBool::new(false));
    let wait_ref = StdArc::clone(&saw_blocking_wait);

    loom_model(Some(3), move || {
        let (vmo, mut writer, reader) = create_pair(1, 0);
        let vmo_signaler = vmo.duplicate();
        let tx0 = LoomTx { id: 9, reserving: false };
        let reader = Arc::new(reader);

        let closer = loom_spawn(move || {
            vmo_signaler.signal(Signals::empty(), FIFO_CLOSED_SIGNAL).unwrap();
        });
        let w = loom_spawn(move || writer.write_transaction(&tx0).unwrap());

        loom::future::block_on(reader.wait_for_data()).unwrap();
        closer.join().unwrap();
        w.join().unwrap();

        if vmo.blocking_wait_count() > 0 {
            wait_ref.store(true, Ordering::Relaxed);
        }
        assert_eq!(reader.pending_transactions_count(), 1);
    });

    assert!(saw_blocking_wait.load(Ordering::Relaxed));
}

#[test]
fn loom_adversarial_cas_livelock_terminates() {
    let saw_ok = StdArc::new(StdAtomicBool::new(false));
    let saw_livelock_closed = StdArc::new(StdAtomicBool::new(false));
    let ok_ref = StdArc::clone(&saw_ok);
    let livelock_ref = StdArc::clone(&saw_livelock_closed);

    loom_model(None, move || {
        let (_vmo, mut writer, mut reader) = create_pair(1, 0);
        let tx0 = LoomTx { id: 0, reserving: false };
        writer.write_transaction(&tx0).unwrap();
        let vmo_adv = reader.vmo().duplicate();
        let vmo_check = vmo_adv.duplicate();

        let adv = loom_spawn(move || {
            for target_w in [0u16, 1u16] {
                let _ = vmo_adv.shared_state_atomic().try_update(
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                    |val| {
                        let w = SharedStateWord(val);
                        (w.layer_seq() == 0).then(|| w.with_write_ptr(target_w).0)
                    },
                );
            }
        });

        let seal_res = reader.seal_layer_and_drain();
        adv.join().unwrap();

        match seal_res {
            Ok((new_layer, mut batch)) => {
                ok_ref.store(true, Ordering::Relaxed);
                assert_eq!(new_layer, 1);
                let items: Vec<_> = batch.drain().collect();
                assert!(items.is_empty() || items == vec![(0, tx0)]);
                reader.commit_batch(batch).unwrap();
            }
            Err(FifoError::InvalidState) => {
                livelock_ref.store(true, Ordering::Relaxed);
                assert!(reader.is_closed());
                assert_ne!(
                    vmo_check.fifo_state_atomic().load(Ordering::Acquire) & FIFO_STATE_CLOSED,
                    0
                );
            }
            Err(other) => panic!("unexpected error under CAS livelock: {other:?}"),
        }
    });

    assert!(saw_ok.load(Ordering::Relaxed));
    assert!(saw_livelock_closed.load(Ordering::Relaxed));
}

#[test]
fn loom_adversarial_credit_cas_livelock_terminates() {
    let saw_ok = StdArc::new(StdAtomicBool::new(false));
    let saw_livelock_closed = StdArc::new(StdAtomicBool::new(false));
    let ok_ref = StdArc::clone(&saw_ok);
    let livelock_ref = StdArc::clone(&saw_livelock_closed);

    loom_model(None, move || {
        let (_vmo, writer, mut reader) = create_pair(1, 1000);
        let vmo_adv = writer.vmo().duplicate();
        let vmo_check = vmo_adv.duplicate();

        // For `capacity_slots = 1`, `max_cas_attempts = 2`. Two monotonic credit shaves by an
        // adversarial peer race against `add_available_metadata_space`'s bounded strong CAS.
        let adv = loom_spawn(move || {
            for _ in 0..2 {
                let _ = vmo_adv.available_metadata_space_atomic().try_update(
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                    |val| val.checked_sub(1),
                );
            }
        });

        let credit_res = reader.add_available_metadata_space(100);
        adv.join().unwrap();

        match credit_res {
            Ok(_) => {
                ok_ref.store(true, Ordering::Relaxed);
                assert!(!reader.is_closed());
            }
            Err(FifoError::InvalidState) => {
                livelock_ref.store(true, Ordering::Relaxed);
                assert!(reader.is_closed());
                assert_eq!(reader.last_known_available_metadata_space(), 1000);
                assert_ne!(
                    vmo_check.fifo_state_atomic().load(Ordering::Acquire) & FIFO_STATE_CLOSED,
                    0
                );
            }
            Err(other) => panic!("unexpected error under credit CAS livelock: {other:?}"),
        }
    });

    assert!(saw_ok.load(Ordering::Relaxed));
    assert!(saw_livelock_closed.load(Ordering::Relaxed));
}
