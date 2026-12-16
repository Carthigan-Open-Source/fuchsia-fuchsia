// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::mem::{MaybeUninit, align_of, size_of};
use std::sync::atomic::{AtomicUsize, Ordering};

use vx_async::{
    BootInstant, CHANNEL_WAIT_SIGNALS, Channel, Executor, Handle, HandleRef, MAX_SLOT_IDX,
    MonotonicInstant, PacketAction, PacketKind, Port, ReceiverSlot, Signals, Status, Timer,
    arm_channel, cancel_slot, decode_port_key, dispatch_slot_packet_with_key_base, encode_port_key,
    has_active_slots, has_raw_handle, init_slots_empty, rearm_channel, rearm_slot, register_slot,
    register_slot_with_key_base, sleep_until, sleep_until_instant,
};

// ============================================================================
// Minimal thread-local mock Zircon kernel + virtual timer hook for host tests
// ============================================================================

const ZX_OK: i32 = 0;
const ZX_ERR_BAD_HANDLE: i32 = -11;
const ZX_ERR_SHOULD_WAIT: i32 = -22;
const ZX_PKT_TYPE_USER: u32 = 0;
const ZX_PKT_TYPE_SIGNAL_ONE: u32 = 1;
const ZX_PKT_TYPE_INTERRUPT: u32 = 7;

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct MockPortPacket {
    key: u64,
    pkt_type: u32,
    status: i32,
    trigger: u32,
    observed: u32,
    count: u64,
    timestamp: i64,
    reserved: u64,
}

const _: () = assert!(size_of::<MockPortPacket>() == 48);
const _: () = assert!(align_of::<MockPortPacket>() == 8);

struct MockKernel {
    next_handle: u32,
    live: BTreeSet<u32>,
    closed: Vec<u32>,
    wait_async_calls: Vec<(u32, u32, u64, u32)>,
    port_cancel_key_calls: Vec<(u32, u32, u64)>,
    port_wait_calls: usize,
    packets: VecDeque<MockPortPacket>,
    force_port_create_err: Option<i32>,
    force_wait_async_err: Option<i32>,
    mono_now: i64,
    boot_now: i64,
    sleep_calls: Vec<i64>,
    force_sleep_status: i32,
}

impl Default for MockKernel {
    fn default() -> Self {
        Self {
            next_handle: 100,
            live: BTreeSet::new(),
            closed: Vec::new(),
            wait_async_calls: Vec::new(),
            port_cancel_key_calls: Vec::new(),
            port_wait_calls: 0,
            packets: VecDeque::new(),
            force_port_create_err: None,
            force_wait_async_err: None,
            mono_now: 1_000,
            boot_now: 5_000,
            sleep_calls: Vec::new(),
            force_sleep_status: ZX_OK,
        }
    }
}

impl MockKernel {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn alloc(&mut self) -> u32 {
        let h = self.next_handle;
        self.next_handle += 1;
        assert!(self.live.insert(h));
        h
    }
}

thread_local! {
    static KERNEL: RefCell<MockKernel> = RefCell::new(MockKernel::default());
}

fn with_kernel<R>(f: impl FnOnce(&mut MockKernel) -> R) -> R {
    KERNEL.with(|k| f(&mut k.borrow_mut()))
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_clock_get_monotonic() -> i64 {
    with_kernel(|k| k.mono_now)
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_clock_get_boot() -> i64 {
    with_kernel(|k| k.boot_now)
}

#[unsafe(no_mangle)]
pub extern "C" fn __vx_sleep_until(deadline: i64) -> i32 {
    with_kernel(|k| {
        k.sleep_calls.push(deadline);
        k.force_sleep_status
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_close(handle: u32) -> i32 {
    with_kernel(|k| {
        if handle == 0 {
            return ZX_OK;
        }
        assert!(
            k.live.remove(&handle),
            "double-close or unknown handle {handle}; closed={:?}",
            k.closed
        );
        k.closed.push(handle);
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_create(_options: u32, out: *mut u32) -> i32 {
    with_kernel(|k| {
        if let Some(err) = k.force_port_create_err {
            return err;
        }
        let h = k.alloc();
        // SAFETY: `out` is a valid aligned out-pointer passed by `Port::create`.
        unsafe {
            *out = h;
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_object_wait_async(
    handle: u32,
    port: u32,
    key: u64,
    signals: u32,
    _options: u32,
) -> i32 {
    with_kernel(|k| {
        if let Some(err) = k.force_wait_async_err {
            return err;
        }
        if !k.live.contains(&handle) || !k.live.contains(&port) {
            return ZX_ERR_BAD_HANDLE;
        }
        k.wait_async_calls.push((handle, port, key, signals));
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_cancel_key(port: u32, options: u32, key: u64) -> i32 {
    with_kernel(|k| {
        if !k.live.contains(&port) {
            return ZX_ERR_BAD_HANDLE;
        }
        k.port_cancel_key_calls.push((port, options, key));
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_wait(port: u32, _deadline: i64, out: *mut MockPortPacket) -> i32 {
    with_kernel(|k| {
        k.port_wait_calls += 1;
        if !k.live.contains(&port) {
            return ZX_ERR_BAD_HANDLE;
        }
        let Some(pkt) = k.packets.pop_front() else {
            return ZX_ERR_SHOULD_WAIT;
        };
        // SAFETY: `out` is a valid aligned out-pointer passed by `Port::wait`.
        unsafe {
            *out = pkt;
        }
        ZX_OK
    })
}

fn alloc_handle() -> Handle {
    let raw = with_kernel(|k| k.alloc());
    // SAFETY: `raw` was just allocated by the mock kernel and is non-zero.
    unsafe { Handle::from_raw(raw).expect("non-zero handle") }
}

fn alloc_port() -> Port {
    let raw = with_kernel(|k| k.alloc());
    // SAFETY: `raw` was just allocated by the mock kernel.
    unsafe { Port::from_raw(raw) }
}

fn dummy_receiver(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    _handle: HandleRef<'_>,
    _observed: Signals,
    _ctx: *mut u8,
) -> PacketAction {
    PacketAction::Stop
}

// ============================================================================
// Timer & instant wrapper tests (R-15)
// ============================================================================

#[test]
fn timer_state_machine_and_instant_wrappers() {
    with_kernel(|k| k.reset());

    assert_eq!(size_of::<MonotonicInstant>(), 8);
    assert_eq!(align_of::<MonotonicInstant>(), 8);
    assert_eq!(size_of::<BootInstant>(), 8);
    assert_eq!(align_of::<BootInstant>(), 8);

    let m = MonotonicInstant::from_nanos(12_345);
    assert_eq!(m.into_nanos(), 12_345);
    assert!(!m.is_infinite());
    assert!(MonotonicInstant::INFINITE.is_infinite());
    assert_eq!(MonotonicInstant::now(), MonotonicInstant::from_nanos(1_000));
    assert_eq!(i64::from(MonotonicInstant::from(777)), 777);

    let b = BootInstant::from_nanos(98_765);
    assert_eq!(b.into_nanos(), 98_765);
    assert!(BootInstant::get() == BootInstant::from_nanos(5_000));
    assert_eq!(BootInstant::ZERO.into_nanos(), 0);
    assert_eq!(BootInstant::INFINITE.into_nanos(), i64::MAX);
    assert_eq!(BootInstant::INFINITE_PAST.into_nanos(), i64::MIN);

    let mut t = Timer::default();
    assert!(!t.is_armed());
    assert_eq!(t.deadline(), None);
    assert_eq!(t.deadline_instant(), None);
    assert!(t.wait() == Err(Status::BAD_STATE));
    assert!(t.wait_once() == Err(Status::BAD_STATE));

    let d = Timer::disarmed();
    assert!(d == t);
    assert!(!d.is_armed());
    assert_eq!(d.deadline(), None);

    t.reset(42_000);
    assert!(t.is_armed());
    assert_eq!(t.deadline(), Some(42_000));
    assert_eq!(t.deadline_instant(), Some(MonotonicInstant::from_nanos(42_000)));
    assert!(t.wait().is_ok());
    with_kernel(|k| assert_eq!(k.sleep_calls, vec![42_000]));
    assert!(t.is_armed());

    t.cancel();
    assert!(!t.is_armed());
    assert_eq!(t.deadline(), None);

    t.reset_instant(MonotonicInstant::from_nanos(55_000));
    assert!(t.wait_once().is_ok());
    with_kernel(|k| assert_eq!(k.sleep_calls, vec![42_000, 55_000]));
    assert!(!t.is_armed());
    assert_eq!(t.deadline(), None);

    assert!(sleep_until_instant(MonotonicInstant::from_nanos(99_000)).is_ok());
    with_kernel(|k| assert_eq!(k.sleep_calls, vec![42_000, 55_000, 99_000]));
}

#[test]
fn timer_past_deadline_fast_path_and_wait_once_preserves_armed_on_error() {
    with_kernel(|k| {
        k.reset();
        k.mono_now = 10_000;
        // Even if the runtime does not support sleeping, `deadline <= now` must
        // succeed immediately without invoking `__vx_sleep_until`.
        k.force_sleep_status = Status::NOT_SUPPORTED.into_raw();
    });

    // Past (`< now`) and exact (`== now`) deadlines take the fast path.
    assert!(sleep_until(-1).is_ok());
    assert!(sleep_until(9_999).is_ok());
    assert!(sleep_until(10_000).is_ok());
    assert!(sleep_until_instant(MonotonicInstant::from_nanos(10_000)).is_ok());
    with_kernel(|k| assert!(k.sleep_calls.is_empty(), "must not park on deadline <= now"));

    let mut past_timer = Timer::at_instant(MonotonicInstant::from_nanos(10_000));
    assert!(past_timer.wait().is_ok());
    assert!(past_timer.is_armed());
    assert!(past_timer.wait_once().is_ok());
    assert!(!past_timer.is_armed(), "wait_once must disarm on fast-path Ok(())");
    with_kernel(|k| assert!(k.sleep_calls.is_empty()));

    // Future deadline (`> now`) with `NOT_SUPPORTED`: `wait_once` MUST NOT disarm!
    let mut future = Timer::at(25_000);
    assert!(future.wait_once() == Err(Status::NOT_SUPPORTED));
    assert!(future.is_armed(), "wait_once must stay armed on NOT_SUPPORTED");
    assert_eq!(future.deadline(), Some(25_000));
    with_kernel(|k| assert_eq!(k.sleep_calls, vec![25_000]));

    // Future deadline with `CANCELED`: `wait_once` MUST NOT disarm!
    with_kernel(|k| k.force_sleep_status = Status::CANCELED.into_raw());
    assert!(future.wait_once() == Err(Status::CANCELED));
    assert!(future.is_armed(), "wait_once must stay armed on CANCELED");
    assert_eq!(future.deadline(), Some(25_000));
    with_kernel(|k| assert_eq!(k.sleep_calls, vec![25_000, 25_000]));

    // Retry succeeds -> `wait_once` disarms cleanly.
    with_kernel(|k| k.force_sleep_status = ZX_OK);
    assert!(future.wait_once().is_ok());
    assert!(!future.is_armed(), "wait_once must disarm once sleep_until returns Ok(())");
    assert_eq!(future.deadline(), None);
}

// ============================================================================
// ReceiverSlot opaque ABI & key encoding tests (CL-3, R-2)
// ============================================================================

#[test]
fn receiver_slot_opaque_layout_and_key_encoding() {
    with_kernel(|k| k.reset());

    assert_eq!(size_of::<ReceiverSlot>(), 32);
    assert_eq!(align_of::<ReceiverSlot>(), 8);
    assert_eq!(ReceiverSlot::__CURRY_ABI_CLASS, "opaque");

    assert_eq!(decode_port_key(encode_port_key(1, 0)), (1, 0));
    assert_eq!(decode_port_key(encode_port_key(42, MAX_SLOT_IDX)), (42, MAX_SLOT_IDX));
    let max_gen = (1u64 << 48) - 1;
    assert_eq!(decode_port_key(encode_port_key(max_gen, 0x1234)), (max_gen, 0x1234));

    let mut uninit_slots = [const { MaybeUninit::<ReceiverSlot>::uninit() }; 2];
    init_slots_empty(&mut uninit_slots);
    // SAFETY: `init_slots_empty` initialized every element.
    let mut slots: [ReceiverSlot; 2] = [unsafe { uninit_slots[0].assume_init_read() }, unsafe {
        uninit_slots[1].assume_init_read()
    }];
    assert!(slots[0].is_empty());
    assert!(!slots[0].is_active());
    assert_eq!(slots[0].generation(), 0);
    assert_eq!(slots[0].raw_handle(), 0);
    assert!(!has_active_slots(&slots));

    // Clearing advances generation monotonically and skips 0.
    slots[0].clear();
    assert_eq!(slots[0].generation(), 1);
    slots[0].clear();
    assert_eq!(slots[0].generation(), 2);

    // Explicit `cancel_slot` forwards to `zx_port_cancel_key` (`Port::cancel`).
    let port = alloc_port();
    let h = alloc_handle();
    let key = encode_port_key(7, 3);
    assert!(cancel_slot(&port, key).is_ok());
    with_kernel(|k| {
        assert_eq!(k.port_cancel_key_calls, vec![(port.raw_handle(), 0, key)]);
    });

    // `ReceiverSlot::clear_on_port` cancels via `zx_port_cancel_key` before closing.
    let h_raw = h.raw_handle();
    assert!(
        register_slot(
            &port,
            &mut slots,
            h,
            Signals::CHANNEL_READABLE,
            dummy_receiver,
            core::ptr::null_mut(),
        ) == Ok(0)
    );
    let slot0_key = encode_port_key(slots[0].generation(), 0);
    slots[0].clear_on_port(&port, 0);
    assert!(slots[0].is_empty());
    with_kernel(|k| {
        assert!(k.port_cancel_key_calls.contains(&(port.raw_handle(), 0, slot0_key)));
        assert!(k.closed.contains(&h_raw));
    });
    drop(port);
    with_kernel(|k| assert!(k.live.is_empty()));
}

// ============================================================================
// Executor opaque-type lifecycle tests
// ============================================================================

#[test]
fn executor_opaque_layout_and_empty_lifecycle() {
    with_kernel(|k| k.reset());

    assert_eq!(size_of::<Executor<'_>>(), 24);
    assert_eq!(align_of::<Executor<'_>>(), 8);

    let mut exec = Executor::empty();
    assert!(!exec.has_port());
    assert!(exec.port().is_invalid());
    assert_eq!(exec.slots_len(), 0);
    assert!(exec.slots().is_empty());

    exec.init_empty();
    assert!(!exec.has_port());
    exec.init_empty();
    drop(exec);

    with_kernel(|k| {
        assert!(k.live.is_empty());
        assert!(k.closed.is_empty());
    });
}

#[test]
fn executor_new_into_and_drop_zero_leaks() {
    with_kernel(|k| k.reset());

    let mut slots = [const { ReceiverSlot::EMPTY }; 3];
    // Pre-populate slot 0 with a stale registration on a temporary port;
    // `Executor::new_into` must close and clear it.
    let tmp_port = alloc_port();
    let stale = alloc_handle();
    let stale_raw = stale.raw_handle();
    assert!(
        register_slot(
            &tmp_port,
            &mut slots,
            stale,
            Signals::CHANNEL_READABLE,
            dummy_receiver,
            core::ptr::null_mut(),
        ) == Ok(0)
    );
    drop(tmp_port);

    let mut exec = Executor::empty();
    assert!(Executor::new_into(&mut slots, &mut exec).is_ok());
    assert!(exec.has_port());
    assert!(!exec.port().is_invalid());
    assert_eq!(exec.slots_len(), 3);
    assert_eq!(exec.slots().len(), 3);
    let port1_raw = exec.port().raw_handle();
    with_kernel(|k| assert!(k.closed.contains(&stale_raw)));

    // Register two handles onto `exec`.
    let h0 = alloc_handle();
    let h0_raw = h0.raw_handle();
    let h1 = alloc_handle();
    let h1_raw = h1.raw_handle();
    assert!(
        exec.register(h0, Signals::CHANNEL_READABLE, dummy_receiver, core::ptr::null_mut())
            == Ok(0)
    );
    assert!(
        exec.register(h1, Signals::CHANNEL_READABLE, dummy_receiver, core::ptr::null_mut())
            == Ok(1)
    );
    // `init_empty` closes all slot handles and the port (skipping redundant
    // per-slot `zx_port_cancel_key` syscalls right before closing the port), and resets to empty.
    exec.init_empty();
    assert!(!exec.has_port());
    assert!(exec.port().is_invalid());
    assert_eq!(exec.slots_len(), 0);
    with_kernel(|k| {
        assert!(k.live.is_empty(), "handles leaked: {:?}", k.live);
        assert!(k.closed.contains(&port1_raw));
        assert!(k.closed.contains(&h0_raw));
        assert!(k.closed.contains(&h1_raw));
        assert!(
            k.port_cancel_key_calls.is_empty(),
            "final Executor drop should close port directly without redundant cancels: {:?}",
            k.port_cancel_key_calls
        );
    });

    // Idempotent: second `init_empty` + automatic `Drop` must not double-close.
    exec.init_empty();
    drop(exec);
    assert!(slots[0].is_empty());
    assert!(slots[1].is_empty());
    assert!(slots[2].is_empty());
    with_kernel(|k| assert!(k.live.is_empty()));
}

#[test]
fn executor_reinit_and_from_parts_into_and_error_safety() {
    with_kernel(|k| k.reset());

    let mut slots_a = [const { ReceiverSlot::EMPTY }; 2];
    let mut slots_b = [const { ReceiverSlot::EMPTY }; 2];
    let mut slots_c = [const { ReceiverSlot::EMPTY }; 2];
    let mut exec = Executor::empty();

    assert!(Executor::new_into(&mut slots_a, &mut exec).is_ok());
    let port_a_raw = exec.port().raw_handle();
    let ha = alloc_handle();
    let ha_raw = ha.raw_handle();
    assert!(
        exec.register(ha, Signals::CHANNEL_READABLE, dummy_receiver, core::ptr::null_mut())
            == Ok(0)
    );

    // If `Port::create` fails during `new_into`, `exec` stays intact without leaking.
    with_kernel(|k| k.force_port_create_err = Some(Status::NO_MEMORY.into_raw()));
    assert!(Executor::new_into(&mut slots_b, &mut exec) == Err(Status::NO_MEMORY));
    assert!(exec.has_port());
    assert_eq!(exec.port().raw_handle(), port_a_raw);
    with_kernel(|k| {
        k.force_port_create_err = None;
        assert!(k.live.contains(&port_a_raw));
        assert!(k.live.contains(&ha_raw));
    });

    // Successful `from_parts_into` tears down `port_a` + `ha` before installing `port_b`.
    let port_b = alloc_port();
    let port_b_raw = port_b.raw_handle();
    Executor::from_parts_into(port_b, &mut slots_c, &mut exec);
    assert_eq!(exec.port().raw_handle(), port_b_raw);
    assert_eq!(exec.slots_len(), 2);
    with_kernel(|k| {
        assert!(!k.live.contains(&port_a_raw));
        assert!(!k.live.contains(&ha_raw));
        assert!(k.live.contains(&port_b_raw));
    });

    // `init_empty` closes `port_b`.
    exec.init_empty();
    assert!(!exec.has_port());
    drop(exec);
    with_kernel(|k| assert!(k.live.is_empty(), "handles leaked: {:?}", k.live));
}

#[test]
fn executor_run_singlethreaded_rearm_close_stop() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    CALLS.store(0, Ordering::SeqCst);

    fn stateful_receiver(
        _port: &Port,
        _slots: &mut [ReceiverSlot],
        slot_idx: usize,
        _handle: HandleRef<'_>,
        _observed: Signals,
        _ctx: *mut u8,
    ) -> PacketAction {
        let n = CALLS.fetch_add(1, Ordering::SeqCst);
        match (slot_idx, n) {
            (0, 0) => PacketAction::Rearm,
            (0, 1) => PacketAction::Close,
            _ => PacketAction::Stop,
        }
    }

    with_kernel(|k| k.reset());

    let mut slots = [const { ReceiverSlot::EMPTY }; 2];
    let mut exec = match Executor::new(&mut slots) {
        Ok(e) => e,
        Err(_) => panic!("Executor::new failed"),
    };

    let h0 = alloc_handle();
    let h1 = alloc_handle();
    assert!(
        exec.register(h0, Signals::CHANNEL_READABLE, stateful_receiver, core::ptr::null_mut())
            == Ok(0)
    );
    assert!(
        exec.register(h1, Signals::CHANNEL_READABLE, stateful_receiver, core::ptr::null_mut())
            == Ok(1)
    );

    let port_raw = exec.port().raw_handle();
    let key0 = encode_port_key(exec.slots()[0].generation(), 0);
    let key1 = encode_port_key(exec.slots()[1].generation(), 1);
    assert_ne!(key0 >> 16, 0);
    assert_ne!(key1 >> 16, 0);

    with_kernel(|k| {
        // Packet 1: slot 0 -> Rearm
        k.packets.push_back(MockPortPacket {
            key: key0,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_READABLE.bits(),
            ..Default::default()
        });
        // Packet 2: slot 0 -> Close
        k.packets.push_back(MockPortPacket {
            key: key0,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_READABLE.bits(),
            ..Default::default()
        });
        // Packet 3: slot 1 -> Stop
        k.packets.push_back(MockPortPacket {
            key: key1,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_READABLE.bits(),
            ..Default::default()
        });
    });

    assert!(exec.run_singlethreaded() == Ok(()));
    assert_eq!(CALLS.load(Ordering::SeqCst), 3);

    // Initial 2 registrations + 1 re-arm = 3 wait_async calls, `zx_port_cancel_key` on close, 0 leaks.
    with_kernel(|k| {
        assert_eq!(k.wait_async_calls.len(), 3);
        assert!(k.port_cancel_key_calls.contains(&(port_raw, 0, key0)));
        assert!(k.live.is_empty(), "handles leaked: {:?}", k.live);
    });
    assert!(slots[0].is_empty());
    assert!(slots[1].is_empty());
}

// ============================================================================
// ABA slot-reuse-after-close protection tests (R-2)
// ============================================================================

#[test]
fn aba_stale_packet_dropped_after_slot_close_and_reuse() {
    static OLD_SLOT0_CALLS: AtomicUsize = AtomicUsize::new(0);
    static NEW_SLOT0_CALLS: AtomicUsize = AtomicUsize::new(0);
    static SLOT1_CALLS: AtomicUsize = AtomicUsize::new(0);
    OLD_SLOT0_CALLS.store(0, Ordering::SeqCst);
    NEW_SLOT0_CALLS.store(0, Ordering::SeqCst);
    SLOT1_CALLS.store(0, Ordering::SeqCst);

    fn old_slot0_receiver(
        _port: &Port,
        _slots: &mut [ReceiverSlot],
        slot_idx: usize,
        _handle: HandleRef<'_>,
        _observed: Signals,
        _ctx: *mut u8,
    ) -> PacketAction {
        assert_eq!(slot_idx, 0);
        OLD_SLOT0_CALLS.fetch_add(1, Ordering::SeqCst);
        PacketAction::Close
    }

    fn new_slot0_receiver(
        _port: &Port,
        _slots: &mut [ReceiverSlot],
        slot_idx: usize,
        _handle: HandleRef<'_>,
        _observed: Signals,
        _ctx: *mut u8,
    ) -> PacketAction {
        assert_eq!(slot_idx, 0);
        NEW_SLOT0_CALLS.fetch_add(1, Ordering::SeqCst);
        PacketAction::Stop
    }

    fn slot1_spawner_receiver(
        port: &Port,
        slots: &mut [ReceiverSlot],
        slot_idx: usize,
        _handle: HandleRef<'_>,
        _observed: Signals,
        _ctx: *mut u8,
    ) -> PacketAction {
        assert_eq!(slot_idx, 1);
        SLOT1_CALLS.fetch_add(1, Ordering::SeqCst);
        // Recycle freed slot 0 with a brand-new handle and receiver!
        let h_new = alloc_handle();
        let reused_idx = register_slot(
            port,
            slots,
            h_new,
            Signals::CHANNEL_READABLE,
            new_slot0_receiver,
            core::ptr::null_mut(),
        )
        .ok()
        .expect("re-register into freed slot 0");
        assert_eq!(reused_idx, 0);
        let new_key = encode_port_key(slots[0].generation(), 0);
        // Enqueue a fresh valid packet for the newly registered slot 0 AFTER the
        // already-queued stale packet for old generation of slot 0.
        with_kernel(|k| {
            k.packets.push_back(MockPortPacket {
                key: new_key,
                pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
                observed: Signals::CHANNEL_READABLE.bits(),
                ..Default::default()
            });
        });
        PacketAction::Close
    }

    with_kernel(|k| k.reset());

    let mut slots = [const { ReceiverSlot::EMPTY }; 2];
    let mut exec = Executor::new(&mut slots).ok().expect("Executor::new");

    let h0_old = alloc_handle();
    let h1 = alloc_handle();
    assert!(
        exec.register(h0_old, Signals::CHANNEL_READABLE, old_slot0_receiver, core::ptr::null_mut())
            == Ok(0)
    );
    assert!(
        exec.register(h1, Signals::CHANNEL_READABLE, slot1_spawner_receiver, core::ptr::null_mut())
            == Ok(1)
    );

    let port_raw = exec.port().raw_handle();
    let old_gen0 = exec.slots()[0].generation();
    let old_key0 = encode_port_key(old_gen0, 0);
    let key1 = encode_port_key(exec.slots()[1].generation(), 1);

    with_kernel(|k| {
        // 1. Deliver old slot 0 -> closes slot 0 (bumps gen, calls zx_port_cancel_key).
        k.packets.push_back(MockPortPacket {
            key: old_key0,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_READABLE.bits(),
            ..Default::default()
        });
        // 2. Deliver slot 1 -> recycles slot 0 with `new_slot0_receiver` & new gen,
        //    and appends fresh `new_key` packet to queue tail.
        k.packets.push_back(MockPortPacket {
            key: key1,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_READABLE.bits(),
            ..Default::default()
        });
        // 3. STALE ABA packet carrying `old_key0` arrives AFTER slot 0 was recycled!
        //    Must be dropped silently without calling `new_slot0_receiver`!
        k.packets.push_back(MockPortPacket {
            key: old_key0,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_PEER_CLOSED.bits(),
            ..Default::default()
        });
        // 4. Also test bare zero-generation key `0` and out-of-bounds slot index `99`.
        k.packets.push_back(MockPortPacket {
            key: 0,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_READABLE.bits(),
            ..Default::default()
        });
        k.packets.push_back(MockPortPacket {
            key: encode_port_key(old_gen0, 99),
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_READABLE.bits(),
            ..Default::default()
        });
    });

    assert!(exec.run_singlethreaded() == Ok(()));
    assert_eq!(OLD_SLOT0_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(SLOT1_CALLS.load(Ordering::SeqCst), 1);
    // `new_slot0_receiver` must be called ONCE (for `new_key`), NOT for stale `old_key0`!
    assert_eq!(NEW_SLOT0_CALLS.load(Ordering::SeqCst), 1);

    with_kernel(|k| {
        assert!(k.port_cancel_key_calls.contains(&(port_raw, 0, old_key0)));
        assert!(k.live.is_empty(), "handles leaked: {:?}", k.live);
    });
    assert!(slots[0].generation() > old_gen0);
}

// ============================================================================
// Empty-executor exit & non-SIGNAL_ONE packet handling tests (R-15)
// ============================================================================

#[test]
fn empty_executor_exits_cleanly_without_waiting() {
    with_kernel(|k| k.reset());

    let mut slots = [const { ReceiverSlot::EMPTY }; 2];
    let exec = Executor::new(&mut slots).ok().expect("Executor::new");

    // 0 active slots -> must return `Ok(())` immediately without calling `zx_port_wait`.
    assert!(exec.run_singlethreaded() == Ok(()));
    with_kernel(|k| {
        assert_eq!(k.port_wait_calls, 0, "empty executor must not block in zx_port_wait");
        assert!(k.live.is_empty(), "handles leaked: {:?}", k.live);
    });
}

#[test]
fn executor_exits_cleanly_when_all_slots_close_without_stop() {
    static CLOSED_COUNT: AtomicUsize = AtomicUsize::new(0);
    CLOSED_COUNT.store(0, Ordering::SeqCst);

    fn close_only_receiver(
        _port: &Port,
        _slots: &mut [ReceiverSlot],
        _slot_idx: usize,
        _handle: HandleRef<'_>,
        _observed: Signals,
        _ctx: *mut u8,
    ) -> PacketAction {
        CLOSED_COUNT.fetch_add(1, Ordering::SeqCst);
        PacketAction::Close
    }

    with_kernel(|k| k.reset());

    let mut slots = [const { ReceiverSlot::EMPTY }; 2];
    let mut exec = Executor::new(&mut slots).ok().expect("Executor::new");

    let h0 = alloc_handle();
    let h1 = alloc_handle();
    assert!(
        exec.register(h0, Signals::CHANNEL_READABLE, close_only_receiver, core::ptr::null_mut())
            == Ok(0)
    );
    assert!(
        exec.register(h1, Signals::CHANNEL_READABLE, close_only_receiver, core::ptr::null_mut())
            == Ok(1)
    );

    let key0 = encode_port_key(exec.slots()[0].generation(), 0);
    let key1 = encode_port_key(exec.slots()[1].generation(), 1);
    with_kernel(|k| {
        k.packets.push_back(MockPortPacket {
            key: key0,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_PEER_CLOSED.bits(),
            ..Default::default()
        });
        k.packets.push_back(MockPortPacket {
            key: key1,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_PEER_CLOSED.bits(),
            ..Default::default()
        });
    });

    // Both slots return `PacketAction::Close` (never `Stop`); executor MUST exit
    // cleanly with `Ok(())` instead of blocking in a 3rd `zx_port_wait`!
    assert!(exec.run_singlethreaded() == Ok(()));
    assert_eq!(CLOSED_COUNT.load(Ordering::SeqCst), 2);
    with_kernel(|k| {
        assert_eq!(k.port_wait_calls, 2, "must not call zx_port_wait after last slot closes");
        assert!(k.live.is_empty(), "handles leaked: {:?}", k.live);
    });
}

#[test]
fn non_signal_one_packets_handled_cleanly_per_packet_kind() {
    assert_eq!(PacketKind::from_raw(ZX_PKT_TYPE_USER), PacketKind::User);
    assert_eq!(PacketKind::from_raw(ZX_PKT_TYPE_SIGNAL_ONE), PacketKind::SignalOne);
    assert_eq!(PacketKind::from_raw(ZX_PKT_TYPE_INTERRUPT), PacketKind::Other);
    assert_eq!(PacketKind::from_raw(0xffff_ffff), PacketKind::Other);

    static DISPATCHED: AtomicUsize = AtomicUsize::new(0);
    DISPATCHED.store(0, Ordering::SeqCst);

    fn stop_receiver(
        _port: &Port,
        _slots: &mut [ReceiverSlot],
        _slot_idx: usize,
        _handle: HandleRef<'_>,
        _observed: Signals,
        _ctx: *mut u8,
    ) -> PacketAction {
        DISPATCHED.fetch_add(1, Ordering::SeqCst);
        PacketAction::Stop
    }

    // 1. `ZX_PKT_TYPE_USER` packet (even carrying an active slot's key) is safely ignored
    //    without touching slot state; subsequent `SIGNAL_ONE` dispatches normally.
    with_kernel(|k| k.reset());
    let mut slots = [const { ReceiverSlot::EMPTY }; 1];
    let mut exec = Executor::new(&mut slots).ok().expect("Executor::new");
    let h0 = alloc_handle();
    assert!(
        exec.register(h0, Signals::CHANNEL_READABLE, stop_receiver, core::ptr::null_mut()) == Ok(0)
    );
    let key0 = encode_port_key(exec.slots()[0].generation(), 0);
    with_kernel(|k| {
        k.packets.push_back(MockPortPacket {
            key: key0,
            pkt_type: ZX_PKT_TYPE_USER,
            observed: 0xdead_beef,
            ..Default::default()
        });
        k.packets.push_back(MockPortPacket {
            key: key0,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_READABLE.bits(),
            ..Default::default()
        });
    });
    assert!(exec.run_singlethreaded() == Ok(()));
    assert_eq!(DISPATCHED.load(Ordering::SeqCst), 1);
    with_kernel(|k| assert!(k.live.is_empty()));

    // 2. Unsupported kernel packet type (`PacketKind::Other`) returns `Err(NOT_SUPPORTED)`
    //    and tears down all owned handles cleanly with zero leaks.
    with_kernel(|k| k.reset());
    let mut slots2 = [const { ReceiverSlot::EMPTY }; 1];
    let mut exec2 = Executor::new(&mut slots2).ok().expect("Executor::new");
    let h1 = alloc_handle();
    assert!(
        exec2.register(h1, Signals::CHANNEL_READABLE, stop_receiver, core::ptr::null_mut())
            == Ok(0)
    );
    let key1 = encode_port_key(exec2.slots()[0].generation(), 0);
    with_kernel(|k| {
        k.packets.push_back(MockPortPacket {
            key: key1,
            pkt_type: ZX_PKT_TYPE_INTERRUPT,
            ..Default::default()
        });
    });
    assert!(exec2.run_singlethreaded() == Err(Status::NOT_SUPPORTED));
    assert!(slots2[0].is_empty());
    with_kernel(|k| assert!(k.live.is_empty(), "handles leaked: {:?}", k.live));
}

#[test]
fn failed_rearm_cancels_closes_bumps_gen_and_exits_when_empty() {
    fn rearm_receiver(
        _port: &Port,
        _slots: &mut [ReceiverSlot],
        _slot_idx: usize,
        _handle: HandleRef<'_>,
        _observed: Signals,
        _ctx: *mut u8,
    ) -> PacketAction {
        with_kernel(|k| k.force_wait_async_err = Some(Status::NO_MEMORY.into_raw()));
        PacketAction::Rearm
    }

    with_kernel(|k| k.reset());

    let mut slots = [const { ReceiverSlot::EMPTY }; 1];
    let mut exec = Executor::new(&mut slots).ok().expect("Executor::new");

    // Verify `register_slot` error path closes handle cleanly without mutating slot.
    let gen_before = exec.slots()[0].generation();
    with_kernel(|k| k.force_wait_async_err = Some(Status::ACCESS_DENIED.into_raw()));
    let bad_h = alloc_handle();
    let bad_raw = bad_h.raw_handle();
    assert!(
        exec.register(bad_h, Signals::CHANNEL_READABLE, rearm_receiver, core::ptr::null_mut())
            == Err(Status::ACCESS_DENIED)
    );
    assert!(exec.slots()[0].is_empty());
    assert_eq!(exec.slots()[0].generation(), gen_before);
    with_kernel(|k| {
        k.force_wait_async_err = None;
        assert!(k.closed.contains(&bad_raw));
    });

    // Register valid handle, then fail re-arm inside callback.
    let h0 = alloc_handle();
    let h0_raw = h0.raw_handle();
    assert!(
        exec.register(h0, Signals::CHANNEL_READABLE, rearm_receiver, core::ptr::null_mut())
            == Ok(0)
    );
    let port_raw = exec.port().raw_handle();
    let gen_armed = exec.slots()[0].generation();
    let key0 = encode_port_key(gen_armed, 0);

    // Table full -> `Status::NO_RESOURCES` closes extra handle cleanly.
    let extra = alloc_handle();
    let extra_raw = extra.raw_handle();
    assert!(
        exec.register(extra, Signals::CHANNEL_READABLE, rearm_receiver, core::ptr::null_mut())
            == Err(Status::NO_RESOURCES)
    );
    with_kernel(|k| assert!(k.closed.contains(&extra_raw)));

    with_kernel(|k| {
        k.packets.push_back(MockPortPacket {
            key: key0,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_READABLE.bits(),
            ..Default::default()
        });
    });

    // Re-arm fails -> cancels wait, closes handle, clears slot, bumps generation, and exits cleanly!
    assert!(exec.run_singlethreaded() == Ok(()));
    assert!(slots[0].is_empty());
    assert!(slots[0].generation() > gen_armed);
    with_kernel(|k| {
        assert_eq!(k.port_wait_calls, 1);
        assert!(k.port_cancel_key_calls.contains(&(port_raw, 0, key0)));
        assert!(k.closed.contains(&h0_raw));
        assert!(k.live.is_empty(), "handles leaked: {:?}", k.live);
    });
}

#[test]
fn channel_arm_rearm_has_raw_handle_and_key_base_dispatch() {
    fn close_rx(
        _port: &Port,
        _slots: &mut [ReceiverSlot],
        _idx: usize,
        _h: HandleRef<'_>,
        _obs: Signals,
        _ctx: *mut u8,
    ) -> PacketAction {
        PacketAction::Close
    }

    with_kernel(|k| k.reset());
    let port = unsafe { Port::from_raw(with_kernel(|k| k.alloc())) };
    let ch = unsafe { Channel::from_raw(with_kernel(|k| k.alloc())) };
    let ch_raw = ch.raw_handle();
    assert!(arm_channel(&port, &ch, 77) == Ok(()));
    with_kernel(|k| {
        assert_eq!(
            k.wait_async_calls.last(),
            Some(&(ch_raw, port.raw_handle(), 77, CHANNEL_WAIT_SIGNALS.bits()))
        );
    });

    let mut opt_ch = Some(ch);
    assert!(rearm_channel(&port, &mut opt_ch, 78));
    assert!(opt_ch.is_some());
    with_kernel(|k| k.force_wait_async_err = Some(ZX_ERR_BAD_HANDLE));
    assert!(!rearm_channel(&port, &mut opt_ch, 79));
    assert!(opt_ch.is_none());
    assert!(!rearm_channel(&port, &mut opt_ch, 80));
    with_kernel(|k| k.force_wait_async_err = None);

    let mut slots = [const { ReceiverSlot::EMPTY }; 2];
    let h = alloc_handle();
    let h_raw = h.raw_handle();
    assert!(!has_raw_handle(&slots, 0));
    assert!(!has_raw_handle(&slots, h_raw));
    let idx = register_slot_with_key_base(
        &port,
        &mut slots,
        10,
        h,
        CHANNEL_WAIT_SIGNALS,
        close_rx,
        core::ptr::null_mut(),
    )
    .ok()
    .expect("register_slot_with_key_base");
    assert_eq!(idx, 0);
    assert!(has_raw_handle(&slots, h_raw));
    let key = encode_port_key(slots[0].generation(), 10);
    assert!(rearm_slot(&port, &mut slots[0], 10));
    assert!(!rearm_slot(&port, &mut slots[0], MAX_SLOT_IDX + 1));
    assert!(slots[0].is_active());
    // Wrong key_base is ignored as stale.
    assert!(
        dispatch_slot_packet_with_key_base(&port, &mut slots, 0, key, Signals::CHANNEL_READABLE)
            .is_none()
    );
    // Matching key_base dispatches and closes.
    assert!(
        dispatch_slot_packet_with_key_base(&port, &mut slots, 10, key, Signals::CHANNEL_READABLE)
            == Some(PacketAction::Close)
    );
    assert!(!has_raw_handle(&slots, h_raw));
    // `clear_on_port_with_key_base` cancels `key_base + slot_idx`, not `slot_idx`.
    let h_kb = alloc_handle();
    let idx_kb = register_slot_with_key_base(
        &port,
        &mut slots,
        10,
        h_kb,
        CHANNEL_WAIT_SIGNALS,
        close_rx,
        core::ptr::null_mut(),
    )
    .ok()
    .expect("register_slot_with_key_base clear");
    let expected_kb_key = encode_port_key(slots[idx_kb].generation(), 10 + idx_kb);
    let wrong_zero_key = encode_port_key(slots[idx_kb].generation(), idx_kb);
    with_kernel(|k| k.port_cancel_key_calls.clear());
    slots[idx_kb].clear_on_port_with_key_base(&port, 10, idx_kb);
    assert!(slots[idx_kb].is_empty());
    with_kernel(|k| {
        assert_eq!(k.port_cancel_key_calls, vec![(port.raw_handle(), 0, expected_kb_key)]);
        assert!(!k.port_cancel_key_calls.iter().any(|&(_, _, c)| c == wrong_zero_key));
    });
    // `clear_on_port_with_key_base` skips cancel on overflow while still clearing the slot.
    let h_ov = alloc_handle();
    let idx_ov = register_slot_with_key_base(
        &port,
        &mut slots,
        1,
        h_ov,
        CHANNEL_WAIT_SIGNALS,
        close_rx,
        core::ptr::null_mut(),
    )
    .ok()
    .expect("register_slot_with_key_base overflow clear");
    with_kernel(|k| k.port_cancel_key_calls.clear());
    slots[idx_ov].clear_on_port_with_key_base(&port, usize::MAX, 1);
    assert!(slots[idx_ov].is_empty());
    with_kernel(|k| assert!(k.port_cancel_key_calls.is_empty()));
    // `rearm_slot` cancels and clears when `zx_object_wait_async` fails.
    let h_fail = alloc_handle();
    assert!(
        register_slot_with_key_base(
            &port,
            &mut slots,
            10,
            h_fail,
            CHANNEL_WAIT_SIGNALS,
            close_rx,
            core::ptr::null_mut(),
        ) == Ok(0)
    );
    let fail_key = encode_port_key(slots[0].generation(), 10);
    with_kernel(|k| {
        k.port_cancel_key_calls.clear();
        k.force_wait_async_err = Some(ZX_ERR_BAD_HANDLE);
    });
    assert!(!rearm_slot(&port, &mut slots[0], 10));
    assert!(slots[0].is_empty());
    with_kernel(|k| {
        k.force_wait_async_err = None;
        assert_eq!(k.port_cancel_key_calls, vec![(port.raw_handle(), 0, fail_key)]);
    });
    // Overflow / out-of-range key_base returns NO_RESOURCES and closes handle.
    let overflow_h = alloc_handle();
    assert!(
        register_slot_with_key_base(
            &port,
            &mut slots,
            MAX_SLOT_IDX + 1,
            overflow_h,
            CHANNEL_WAIT_SIGNALS,
            close_rx,
            core::ptr::null_mut(),
        ) == Err(Status::NO_RESOURCES)
    );
    drop(port);
    with_kernel(|k| assert!(k.live.is_empty(), "handles leaked: {:?}", k.live));
}

#[test]
fn executor_run_singlethreaded_in_place_resets_and_closes() {
    fn stop_rx(
        _port: &Port,
        _slots: &mut [ReceiverSlot],
        _slot_idx: usize,
        _handle: HandleRef<'_>,
        _observed: Signals,
        _ctx: *mut u8,
    ) -> PacketAction {
        PacketAction::Stop
    }

    with_kernel(|k| k.reset());
    let mut slots = [const { ReceiverSlot::EMPTY }; 1];
    let mut exec = Executor::empty();
    assert!(Executor::new_into(&mut slots, &mut exec).is_ok());
    let h0 = alloc_handle();
    assert!(exec.register(h0, Signals::CHANNEL_READABLE, stop_rx, core::ptr::null_mut()) == Ok(0));
    let key0 = encode_port_key(exec.slots()[0].generation(), 0);
    with_kernel(|k| {
        k.packets.push_back(MockPortPacket {
            key: key0,
            pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
            observed: Signals::CHANNEL_READABLE.bits(),
            ..Default::default()
        });
    });
    assert!(exec.run_singlethreaded_in_place() == Ok(()));
    assert!(!exec.has_port());
    assert_eq!(exec.slots_len(), 0);
    with_kernel(|k| assert!(k.live.is_empty(), "handles leaked: {:?}", k.live));
    drop(exec);
    with_kernel(|k| assert!(k.live.is_empty(), "handles leaked after drop: {:?}", k.live));
}
