// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::MapKey;
use crate::maps::{Map, MapValueRef, RingBufferReservations, RingBufferWakeupPolicy};
use ebpf::{
    BpfValue, EbpfBufferPtr, EbpfHelperImpl, EbpfProgramContext, FromBpfValue, HelperSet, MapFlags,
};
use inspect_stubs::track_stub;
use linux_uapi::{
    BPF_F_CURRENT_NETNS, BPF_SK_STORAGE_GET_F_CREATE, EINVAL, IPPROTO_TCP, IPPROTO_UDP,
    bpf_func_id_BPF_FUNC_get_current_pid_tgid, bpf_func_id_BPF_FUNC_get_current_uid_gid,
    bpf_func_id_BPF_FUNC_get_netns_cookie, bpf_func_id_BPF_FUNC_get_retval,
    bpf_func_id_BPF_FUNC_get_smp_processor_id, bpf_func_id_BPF_FUNC_get_socket_cookie,
    bpf_func_id_BPF_FUNC_get_socket_uid, bpf_func_id_BPF_FUNC_ktime_get_boot_ns,
    bpf_func_id_BPF_FUNC_ktime_get_coarse_ns, bpf_func_id_BPF_FUNC_ktime_get_ns,
    bpf_func_id_BPF_FUNC_map_delete_elem, bpf_func_id_BPF_FUNC_map_lookup_elem,
    bpf_func_id_BPF_FUNC_map_update_elem, bpf_func_id_BPF_FUNC_probe_read_str,
    bpf_func_id_BPF_FUNC_probe_read_user, bpf_func_id_BPF_FUNC_probe_read_user_str,
    bpf_func_id_BPF_FUNC_ringbuf_discard, bpf_func_id_BPF_FUNC_ringbuf_reserve,
    bpf_func_id_BPF_FUNC_ringbuf_submit, bpf_func_id_BPF_FUNC_set_retval,
    bpf_func_id_BPF_FUNC_sk_fullsock, bpf_func_id_BPF_FUNC_sk_lookup_tcp,
    bpf_func_id_BPF_FUNC_sk_lookup_udp, bpf_func_id_BPF_FUNC_sk_release,
    bpf_func_id_BPF_FUNC_sk_storage_get, bpf_func_id_BPF_FUNC_skb_load_bytes,
    bpf_func_id_BPF_FUNC_skb_load_bytes_relative, bpf_func_id_BPF_FUNC_spin_lock,
    bpf_func_id_BPF_FUNC_spin_unlock, bpf_func_id_BPF_FUNC_trace_printk,
    bpf_map_type_BPF_MAP_TYPE_RINGBUF, bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
    bpf_sock_tuple__bindgen_ty_1__bindgen_ty_1, bpf_sock_tuple__bindgen_ty_1__bindgen_ty_2, gid_t,
    pid_t, uid_t,
};
use smallvec::SmallVec;
use zerocopy::IntoBytes as _;

pub trait MapsContext<'a> {
    fn on_map_access(&mut self, map: &Map);
    fn add_value_ref(&mut self, map_ref: MapValueRef<'a>);

    /// Returns the active ring buffer reservations for this program run.
    fn ringbuf_reservations(&mut self) -> &mut RingBufferReservations<'a>;
}

pub trait MapsProgramContext: EbpfProgramContext {
    fn on_map_access(context: &mut Self::RunContext<'_>, map: &Map);
    fn add_value_ref<'a>(context: &mut Self::RunContext<'a>, map_ref: MapValueRef<'a>);

    /// Returns the active ring buffer reservations for this program run.
    fn ringbuf_reservations<'a, 'b>(
        context: &'b mut Self::RunContext<'a>,
    ) -> &'b mut RingBufferReservations<'a>;
}

impl<C: EbpfProgramContext> MapsProgramContext for C
where
    for<'a> C::RunContext<'a>: MapsContext<'a>,
{
    fn on_map_access(context: &mut Self::RunContext<'_>, map: &Map) {
        context.on_map_access(map);
    }

    fn add_value_ref<'a>(context: &mut Self::RunContext<'a>, map_ref: MapValueRef<'a>) {
        context.add_value_ref(map_ref);
    }

    fn ringbuf_reservations<'a, 'b>(
        context: &'b mut Self::RunContext<'a>,
    ) -> &'b mut RingBufferReservations<'a> {
        context.ringbuf_reservations()
    }
}

extern "C" fn bpf_map_lookup_elem<'a, C: MapsProgramContext>(
    context: &mut C::RunContext<'a>,
    map: BpfValue,
    key: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    // SAFETY: The `map` must be a reference to a `Map` object kept alive by the program itself.
    let map: &Map = unsafe { &*map.as_ptr::<Map>() };

    // SAFETY: safety is ensured by the verifier.
    let key = unsafe { EbpfBufferPtr::new(key.as_ptr::<u8>(), map.schema.key_size as usize) };
    let key: MapKey = key.load();

    C::on_map_access(context, map);

    let Some(value_ref) = map.lookup(&key) else {
        return BpfValue::default();
    };

    let result: BpfValue = value_ref.ptr().raw_ptr().into();

    // If this is a map with ref-counted elements then save the reference for
    // the lifetime of the program.
    if value_ref.is_ref_counted() {
        C::add_value_ref(context, value_ref);
    }

    result
}

extern "C" fn bpf_map_update_elem<C: MapsProgramContext>(
    context: &mut C::RunContext<'_>,
    map: BpfValue,
    key: BpfValue,
    value: BpfValue,
    flags: BpfValue,
    _: BpfValue,
) -> BpfValue {
    // SAFETY: The `map` must be a reference to a `Map` object kept alive by the program itself.
    let map: &Map = unsafe { &*map.as_ptr::<Map>() };

    assert!(!map.schema.flags.contains(MapFlags::ProgReadOnly));

    // TODO(https://fxbug.dev/496639039): This should be checked by the verifier.
    if map.schema.map_type == bpf_map_type_BPF_MAP_TYPE_SK_STORAGE {
        return BpfValue::default();
    }

    // SAFETY: safety is ensured by the verifier.
    let key = unsafe { EbpfBufferPtr::new(key.as_ptr::<u8>(), map.schema.key_size as usize) };
    let key: MapKey = key.load();

    // SAFETY: safety is ensured by the verifier.
    let value = unsafe { EbpfBufferPtr::new(value.as_ptr::<u8>(), map.schema.value_size as usize) };
    let flags = flags.as_u64();

    C::on_map_access(context, map);

    map.update(&key, value, flags).map(|_| 0).unwrap_or(u64::MAX).into()
}

extern "C" fn bpf_map_delete_elem<C: MapsProgramContext>(
    context: &mut C::RunContext<'_>,
    map: BpfValue,
    key: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    // SAFETY: The `map` must be a reference to a `Map` object kept alive by the program itself.
    let map: &Map = unsafe { &*map.as_ptr::<Map>() };

    assert!(!map.schema.flags.contains(MapFlags::ProgReadOnly));

    // TODO(https://fxbug.dev/496639039): This should be checked by the verifier.
    if map.schema.map_type == bpf_map_type_BPF_MAP_TYPE_SK_STORAGE {
        return BpfValue::default();
    }

    // SAFETY: safety is ensured by the verifier.
    let key = unsafe { EbpfBufferPtr::new(key.as_ptr::<u8>(), map.schema.key_size as usize) };
    let key: MapKey = key.load();

    C::on_map_access(context, map);

    map.delete(&key).map(|_| 0).unwrap_or(u64::MAX).into()
}

extern "C" fn bpf_trace_printk<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    _fmt: BpfValue,
    _fmt_size: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    track_stub!(TODO("https://fxbug.dev/534355500"), "bpf_trace_printk");
    0.into()
}

extern "C" fn bpf_ktime_get_ns<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    zx::MonotonicInstant::get().into_nanos().into()
}

extern "C" fn bpf_ringbuf_reserve<'a, C: MapsProgramContext>(
    context: &mut C::RunContext<'a>,
    map: BpfValue,
    size: BpfValue,
    flags: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    // SAFETY: The safety of the operation is ensured by the bpf verifier. The `map` must be a
    // reference to a `Map` object kept alive by the program itself.
    let map: &'a Map = unsafe { &*map.as_ptr::<Map>() };

    // Map type is checked by the verifier.
    assert!(map.schema.map_type == bpf_map_type_BPF_MAP_TYPE_RINGBUF);

    let Ok(size) = u32::try_from(size) else {
        return BpfValue::default();
    };
    let flags = u64::from(flags);

    C::on_map_access(context, map);

    match map.ringbuf_reserve(size, flags) {
        Ok(data_addr) => {
            C::ringbuf_reservations(context).push(data_addr, map);
            BpfValue::from(data_addr)
        }
        Err(_) => BpfValue::default(),
    }
}

extern "C" fn bpf_ringbuf_submit<'a, C: MapsProgramContext>(
    context: &mut C::RunContext<'a>,
    data: BpfValue,
    flags: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    let flags = RingBufferWakeupPolicy::from(flags);
    let data_addr = data.as_usize();
    let map = C::ringbuf_reservations(context).remove(data_addr);
    C::on_map_access(context, map);
    map.ringbuf_submit(data_addr, flags);
    0.into()
}

extern "C" fn bpf_ringbuf_discard<'a, C: MapsProgramContext>(
    context: &mut C::RunContext<'a>,
    data: BpfValue,
    flags: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    let flags = RingBufferWakeupPolicy::from(flags);
    let data_addr = data.as_usize();
    let map = C::ringbuf_reservations(context).remove(data_addr);
    C::on_map_access(context, map);
    map.ringbuf_discard(data_addr, flags);
    0.into()
}

extern "C" fn bpf_ktime_get_boot_ns<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    track_stub!(TODO("https://fxbug.dev/534355721"), "bpf_ktime_get_boot_ns");
    0.into()
}

extern "C" fn bpf_probe_read_user<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    dst: BpfValue,
    size: BpfValue,
    _src: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    track_stub!(TODO("https://fxbug.dev/534354547"), "bpf_probe_read_user");
    // The real helper copies `size` bytes from user memory into `dst`. Until
    // that is implemented, zero `dst`: the verifier models it as written
    // (`output: true`), so leaving it untouched would let the program read back
    // uninitialized executor memory.
    let size = size.as_usize();
    if size > 0 {
        // SAFETY: the verifier guarantees `dst` points to `size` writable bytes
        // (MemoryParameter { output: true, size: Reference { index: 1 } }).
        unsafe { std::ptr::write_bytes(dst.as_ptr::<u8>(), 0, size) };
    }
    0.into()
}

extern "C" fn bpf_probe_read_user_str<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    dst: BpfValue,
    size: BpfValue,
    _src: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    track_stub!(TODO("https://fxbug.dev/534355539"), "bpf_probe_read_user_str");
    // The real helper copies a NUL-terminated string from user memory into
    // `dst`. Until that is implemented, zero `dst`: the verifier models it as
    // written (`output: true`), so leaving it untouched would let the program
    // read back uninitialized executor memory.
    let size = size.as_usize();
    if size > 0 {
        // SAFETY: the verifier guarantees `dst` points to `size` writable bytes
        // (MemoryParameter { output: true, size: Reference { index: 1 } }).
        unsafe { std::ptr::write_bytes(dst.as_ptr::<u8>(), 0, size) };
    }
    0.into()
}

extern "C" fn bpf_ktime_get_coarse_ns<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    track_stub!(TODO("https://fxbug.dev/534355976"), "bpf_ktime_get_coarse_ns");
    0.into()
}

extern "C" fn bpf_probe_read_str<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    track_stub!(TODO("https://fxbug.dev/534355560"), "bpf_probe_read_str");
    0.into()
}

extern "C" fn bpf_get_smp_processor_id<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    track_stub!(TODO("https://fxbug.dev/534354909"), "bpf_get_smp_processor_id");
    0.into()
}

pub trait CurrentTaskContext {
    fn get_uid_gid(&self) -> (uid_t, gid_t);
    fn get_tid_tgid(&self) -> (pid_t, pid_t);
}

pub trait CurrentTaskProgramContext: EbpfProgramContext {
    fn get_uid_gid<'a>(context: &mut Self::RunContext<'a>) -> (uid_t, gid_t);
    fn get_tid_tgid<'a>(context: &mut Self::RunContext<'a>) -> (pid_t, pid_t);
}

impl<C: EbpfProgramContext> CurrentTaskProgramContext for C
where
    for<'a> C::RunContext<'a>: CurrentTaskContext,
{
    fn get_uid_gid<'a>(context: &mut Self::RunContext<'a>) -> (uid_t, gid_t) {
        context.get_uid_gid()
    }
    fn get_tid_tgid<'a>(context: &mut Self::RunContext<'a>) -> (pid_t, pid_t) {
        context.get_tid_tgid()
    }
}

extern "C" fn bpf_get_current_uid_gid<C: CurrentTaskProgramContext>(
    context: &mut C::RunContext<'_>,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    let (uid, gid) = C::get_uid_gid(context);
    (uid as u64 | (gid as u64) << 32).into()
}

extern "C" fn bpf_get_current_pid_tgid<C: CurrentTaskProgramContext>(
    context: &mut C::RunContext<'_>,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    let (pid, tgid) = C::get_tid_tgid(context);
    (pid as u64 | (tgid as u64) << 32).into()
}

/// Trait for eBPF values that are associated with a socket cookie.
pub trait HasSocketCookie {
    fn get_socket_cookie(&self) -> Option<u64>;
}

/// Trait for `EbpfProgramContext` that supports `bpf_get_socket_cookie`.
pub trait SocketCookieProgramContext: EbpfProgramContext {
    type Arg1WithSocketCookie<'a>: FromBpfValue<Self::RunContext<'a>> + HasSocketCookie;
}

impl<C> SocketCookieProgramContext for C
where
    C: EbpfProgramContext,
    for<'a> Self::Arg1<'a>: FromBpfValue<Self::RunContext<'a>> + HasSocketCookie,
{
    type Arg1WithSocketCookie<'a> = Self::Arg1<'a>;
}

extern "C" fn bpf_get_socket_cookie<'a, C: SocketCookieProgramContext>(
    context: &mut C::RunContext<'a>,
    arg1: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    // SAFETY: Verifier checks that the argument points at the value
    // that was passed as the first argument.
    let arg1 = unsafe { C::Arg1WithSocketCookie::from_bpf_value(context, arg1) };
    arg1.get_socket_cookie().unwrap_or(0).into()
}

// A trait for eBPF run context with `bpf_sock` pointers.
pub trait BpfSockContext: Sized {
    type BpfSockRef: HasSocketCookie + FromBpfValue<Self>;
}

pub trait SkStorageProgramContext: EbpfProgramContext {
    type BpfSockRef<'a>: HasSocketCookie + FromBpfValue<Self::RunContext<'a>>;
}

impl<C> SkStorageProgramContext for C
where
    C: EbpfProgramContext,
    for<'a> C::RunContext<'a>: BpfSockContext,
{
    type BpfSockRef<'a> = <C::RunContext<'a> as BpfSockContext>::BpfSockRef;
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LoadBytesBase {
    MacHeader,
    NetworkHeader,
}

/// Trait for `__sk_buff` implementations passed to eBPF programs.
pub trait SkBuff {
    fn get_socket_uid(&self) -> Option<uid_t>;
    fn load_bytes_relative(
        &self,
        base: LoadBytesBase,
        offset: usize,
        buf: EbpfBufferPtr<'_>,
    ) -> i64;
}

/// Trait for `EbpfProgramContext` where the first argument is a `__sk_buff`.
pub trait SkBuffProgramContext: EbpfProgramContext {
    type SkBuff<'a>: FromBpfValue<Self::RunContext<'a>> + SkBuff;
}

impl<C> SkBuffProgramContext for C
where
    C: EbpfProgramContext,
    for<'a> Self::Arg1<'a>: FromBpfValue<Self::RunContext<'a>> + SkBuff,
{
    type SkBuff<'a> = Self::Arg1<'a>;
}

extern "C" fn bpf_get_socket_uid<'a, C: SkBuffProgramContext>(
    context: &mut C::RunContext<'a>,
    sk_buf: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    const OVERFLOW_UID: uid_t = 65534;
    // SAFETY: The verifier checks that `sk_buf` has `Type::StructParameter { id: SK_BUF_ID }`,
    // and `C::Arg1` (`C::SkBuff`) is the only `SK_BUF_ID` value exposed to programs in `C`, so
    // `sk_buf` must point to the `C::Arg1` value passed into the program.
    let sk_buf = unsafe { C::SkBuff::from_bpf_value(context, sk_buf) };
    sk_buf.get_socket_uid().unwrap_or(OVERFLOW_UID).into()
}

fn skb_load_bytes_common<'a, C: SkBuffProgramContext>(
    context: &mut C::RunContext<'a>,
    sk_buf: BpfValue,
    base: LoadBytesBase,
    offset: BpfValue,
    to: BpfValue,
    len: BpfValue,
) -> BpfValue {
    let Ok(offset) = offset.as_u64().try_into() else {
        return u64::MAX.into();
    };

    // SAFETY: The verifier ensures that `to` points to a valid buffer of at
    // least `len` bytes that the eBPF program has permission to access.
    let buf = unsafe { EbpfBufferPtr::new(to.as_ptr::<u8>(), len.as_u64() as usize) };

    // SAFETY: The verifier checks that `sk_buf` has `Type::StructParameter { id: SK_BUF_ID }`,
    // and `C::Arg1` (`C::SkBuff`) is the only `SK_BUF_ID` value exposed to programs in `C`, so
    // `sk_buf` must point to the `C::Arg1` value passed into the program.
    let sk_buf = unsafe { C::SkBuff::from_bpf_value(context, sk_buf) };
    sk_buf.load_bytes_relative(base, offset, buf).into()
}

extern "C" fn bpf_skb_load_bytes<'a, C: SkBuffProgramContext>(
    context: &mut C::RunContext<'a>,
    sk_buf: BpfValue,
    offset: BpfValue,
    to: BpfValue,
    len: BpfValue,
    _: BpfValue,
) -> BpfValue {
    skb_load_bytes_common::<C>(context, sk_buf, LoadBytesBase::NetworkHeader, offset, to, len)
}

extern "C" fn bpf_skb_load_bytes_relative<'a, C: SkBuffProgramContext>(
    context: &mut C::RunContext<'a>,
    sk_buf: BpfValue,
    offset: BpfValue,
    to: BpfValue,
    len: BpfValue,
    start_header: BpfValue,
) -> BpfValue {
    let base = match start_header.as_u64() {
        0 => LoadBytesBase::MacHeader,
        1 => LoadBytesBase::NetworkHeader,
        _ => return u64::MAX.into(),
    };
    skb_load_bytes_common::<C>(context, sk_buf, base, offset, to, len)
}

extern "C" fn bpf_sk_storage_get<'a, C: SkStorageProgramContext + MapsProgramContext>(
    context: &mut C::RunContext<'a>,
    map: BpfValue,
    sk: BpfValue,
    value: BpfValue,
    flags: BpfValue,
    _: BpfValue,
) -> BpfValue {
    if sk.is_zero() {
        return BpfValue::default();
    }

    // SAFETY: Verifier ensures that `sk` is either null or a pointer to
    // `bpf_sock`. The null case is checked above.
    let bpf_sock = unsafe { C::BpfSockRef::from_bpf_value(context, sk) };

    // Use socket cookie to identify the socket in the map.
    let Some(socket_id) = bpf_sock.get_socket_cookie() else {
        return BpfValue::default();
    };

    let key = socket_id.as_bytes();

    // SAFETY: The `map` must be a reference to a `Map` object kept alive by the program itself.
    let map: &Map = unsafe { &*map.as_ptr::<Map>() };

    // Checked by the verifier.
    assert!(map.schema.map_type == bpf_map_type_BPF_MAP_TYPE_SK_STORAGE);

    C::on_map_access(context, map);

    if let Some(value_ref) = map.lookup(key) {
        let result: BpfValue = value_ref.ptr().raw_ptr().into();
        C::add_value_ref(context, value_ref);
        return result;
    }

    if flags.as_u32() & BPF_SK_STORAGE_GET_F_CREATE != 0 {
        let mut vec;
        let init_val = if value.as_u64() == 0 {
            vec = SmallVec::<[u8; 128]>::new();
            vec.resize(map.schema.value_size as usize, 0);
            (&mut vec[..]).into()
        } else {
            // SAFETY: The verifier ensures that `value` points to a valid buffer.
            unsafe { EbpfBufferPtr::new(value.as_ptr::<u8>(), map.schema.value_size as usize) }
        };

        let r = map.update(key, init_val, 0);
        if r.is_ok() {
            if let Some(value_ref) = map.lookup(key) {
                let result: BpfValue = value_ref.ptr().raw_ptr().into();
                C::add_value_ref(context, value_ref);
                return result;
            }
        }
    }

    BpfValue::default()
}

extern "C" fn bpf_sk_fullsock<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    sk: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    sk
}

pub trait ReturnValueContext {
    fn set_retval(&mut self, value: i32) -> i32;
    fn get_retval(&self) -> i32;
}

pub trait ReturnValueProgramContext: EbpfProgramContext {
    fn set_retval<'a>(context: &mut Self::RunContext<'a>, value: i32) -> i32;
    fn get_retval<'a>(context: &mut Self::RunContext<'a>) -> i32;
}

impl<C: EbpfProgramContext> ReturnValueProgramContext for C
where
    for<'a> C::RunContext<'a>: ReturnValueContext,
{
    fn set_retval<'a>(context: &mut Self::RunContext<'a>, value: i32) -> i32 {
        context.set_retval(value)
    }
    fn get_retval<'a>(context: &mut Self::RunContext<'a>) -> i32 {
        context.get_retval()
    }
}

extern "C" fn bpf_set_retval<C: ReturnValueProgramContext>(
    context: &mut C::RunContext<'_>,
    value: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    C::set_retval(context, value.as_i32()).into()
}

extern "C" fn bpf_get_retval<C: ReturnValueProgramContext>(
    context: &mut C::RunContext<'_>,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    C::get_retval(context).into()
}

/// Transport protocol for socket lookup helpers (`bpf_sk_lookup_tcp` / `bpf_sk_lookup_udp`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SocketLookupProto {
    Tcp,
    Udp,
}

impl From<SocketLookupProto> for u64 {
    fn from(proto: SocketLookupProto) -> Self {
        match proto {
            SocketLookupProto::Tcp => u64::from(IPPROTO_TCP),
            SocketLookupProto::Udp => u64::from(IPPROTO_UDP),
        }
    }
}

/// Decoded address tuple passed to `bpf_sk_lookup_tcp` / `bpf_sk_lookup_udp`.
///
/// IP addresses are stored in network byte order (big-endian bytes), while
/// ports are converted to host byte order.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SocketLookupTuple {
    Ipv4 { saddr: [u8; 4], daddr: [u8; 4], sport: u16, dport: u16 },
    Ipv6 { saddr: [u8; 16], daddr: [u8; 16], sport: u16, dport: u16 },
}

/// Trait for eBPF run contexts that support `bpf_sk_lookup_tcp`,
/// `bpf_sk_lookup_udp`, and `bpf_sk_release`.
pub trait SkLookupContext {
    /// Looks up a local socket matching `proto` and `tuple`.
    ///
    /// Returns a pointer to a `bpf_sock` object (as a `BpfValue`) that remains
    /// valid until passed to [`Self::sk_release`] or until the program run ends.
    fn sk_lookup(&mut self, proto: SocketLookupProto, tuple: SocketLookupTuple)
    -> Option<BpfValue>;

    /// Releases a socket pointer previously returned by [`Self::sk_lookup`].
    ///
    /// Returns `0` on success or a negative errno (e.g. `-EINVAL`) on error.
    fn sk_release(&mut self, sk: BpfValue) -> i64;
}

pub trait SkLookupProgramContext: EbpfProgramContext {
    fn sk_lookup(
        context: &mut Self::RunContext<'_>,
        proto: SocketLookupProto,
        tuple: SocketLookupTuple,
    ) -> Option<BpfValue>;
    fn sk_release(context: &mut Self::RunContext<'_>, sk: BpfValue) -> i64;
}

impl<C: EbpfProgramContext> SkLookupProgramContext for C
where
    for<'a> C::RunContext<'a>: SkLookupContext,
{
    fn sk_lookup(
        context: &mut Self::RunContext<'_>,
        proto: SocketLookupProto,
        tuple: SocketLookupTuple,
    ) -> Option<BpfValue> {
        context.sk_lookup(proto, tuple)
    }

    fn sk_release(context: &mut Self::RunContext<'_>, sk: BpfValue) -> i64 {
        context.sk_release(sk)
    }
}

fn bpf_sk_lookup_common<C: SkLookupProgramContext>(
    context: &mut C::RunContext<'_>,
    proto: SocketLookupProto,
    tuple: BpfValue,
    tuple_size: BpfValue,
    netns: BpfValue,
    flags: BpfValue,
) -> BpfValue {
    const IPV4_TUPLE_SIZE: usize =
        std::mem::size_of::<bpf_sock_tuple__bindgen_ty_1__bindgen_ty_1>();
    const IPV6_TUPLE_SIZE: usize =
        std::mem::size_of::<bpf_sock_tuple__bindgen_ty_1__bindgen_ty_2>();

    // Only `flags == 0` is supported.
    if flags.as_u64() != 0 {
        return BpfValue::default();
    }

    // Only the current network namespace (`BPF_F_CURRENT_NETNS = -1`) is supported.
    let netns = netns.as_u64();
    if netns != (BPF_F_CURRENT_NETNS as i64 as u64) {
        if netns <= i32::MAX as u64 {
            track_stub!(
                TODO("https://fxbug.dev/595728298"),
                "bpf_sk_lookup non-current netns",
                proto
            );
        }
        return BpfValue::default();
    }

    let Ok(tuple_size) = usize::try_from(tuple_size.as_u64()) else {
        return BpfValue::default();
    };

    if tuple.is_zero() || (tuple_size != IPV4_TUPLE_SIZE && tuple_size != IPV6_TUPLE_SIZE) {
        return BpfValue::default();
    }

    // SAFETY: The verifier ensures that `tuple` points to at least `tuple_size`
    // readable bytes.
    let buf = unsafe { EbpfBufferPtr::new(tuple.as_ptr::<u8>(), tuple_size) };
    let bytes = buf.load::<IPV6_TUPLE_SIZE>();

    let parsed_tuple = match tuple_size {
        IPV4_TUPLE_SIZE => SocketLookupTuple::Ipv4 {
            saddr: bytes[0..4].try_into().unwrap(),
            daddr: bytes[4..8].try_into().unwrap(),
            sport: u16::from_be_bytes([bytes[8], bytes[9]]),
            dport: u16::from_be_bytes([bytes[10], bytes[11]]),
        },
        IPV6_TUPLE_SIZE => SocketLookupTuple::Ipv6 {
            saddr: bytes[0..16].try_into().unwrap(),
            daddr: bytes[16..32].try_into().unwrap(),
            sport: u16::from_be_bytes([bytes[32], bytes[33]]),
            dport: u16::from_be_bytes([bytes[34], bytes[35]]),
        },
        _ => unreachable!(),
    };

    C::sk_lookup(context, proto, parsed_tuple).unwrap_or_default()
}

extern "C" fn bpf_sk_lookup_tcp<C: SkLookupProgramContext>(
    context: &mut C::RunContext<'_>,
    _ctx: BpfValue,
    tuple: BpfValue,
    tuple_size: BpfValue,
    netns: BpfValue,
    flags: BpfValue,
) -> BpfValue {
    bpf_sk_lookup_common::<C>(context, SocketLookupProto::Tcp, tuple, tuple_size, netns, flags)
}

extern "C" fn bpf_sk_lookup_udp<C: SkLookupProgramContext>(
    context: &mut C::RunContext<'_>,
    _ctx: BpfValue,
    tuple: BpfValue,
    tuple_size: BpfValue,
    netns: BpfValue,
    flags: BpfValue,
) -> BpfValue {
    bpf_sk_lookup_common::<C>(context, SocketLookupProto::Udp, tuple, tuple_size, netns, flags)
}

extern "C" fn bpf_sk_release<C: SkLookupProgramContext>(
    context: &mut C::RunContext<'_>,
    sk: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    if sk.is_zero() {
        return (-i64::from(EINVAL)).into();
    }
    C::sk_release(context, sk).into()
}

extern "C" fn bpf_get_netns_cookie<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    track_stub!(TODO("https://fxbug.dev/534354509"), "bpf_get_netns_cookie");
    const DEFAULT_NETWORK_NAMESPACE_COOKIE: u64 = 1;
    DEFAULT_NETWORK_NAMESPACE_COOKIE.into()
}

extern "C" fn bpf_spin_lock<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    _lock: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    track_stub!(TODO("https://fxbug.dev/598215716"), "bpf_spin_lock");
    0.into()
}

extern "C" fn bpf_spin_unlock<C: EbpfProgramContext>(
    _context: &mut C::RunContext<'_>,
    _lock: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
    _: BpfValue,
) -> BpfValue {
    track_stub!(TODO("https://fxbug.dev/598215716"), "bpf_spin_unlock");
    0.into()
}

fn get_common_helpers<C: MapsProgramContext>() -> impl Iterator<Item = (u32, EbpfHelperImpl<C>)> {
    [
        (bpf_func_id_BPF_FUNC_ktime_get_boot_ns, EbpfHelperImpl(bpf_ktime_get_boot_ns::<C>)),
        (bpf_func_id_BPF_FUNC_ktime_get_coarse_ns, EbpfHelperImpl(bpf_ktime_get_coarse_ns::<C>)),
        (bpf_func_id_BPF_FUNC_ktime_get_ns, EbpfHelperImpl(bpf_ktime_get_ns::<C>)),
        (bpf_func_id_BPF_FUNC_map_delete_elem, EbpfHelperImpl(bpf_map_delete_elem::<C>)),
        (bpf_func_id_BPF_FUNC_map_lookup_elem, EbpfHelperImpl(bpf_map_lookup_elem::<C>)),
        (bpf_func_id_BPF_FUNC_map_update_elem, EbpfHelperImpl(bpf_map_update_elem::<C>)),
        (bpf_func_id_BPF_FUNC_probe_read_str, EbpfHelperImpl(bpf_probe_read_str::<C>)),
        (bpf_func_id_BPF_FUNC_probe_read_user, EbpfHelperImpl(bpf_probe_read_user::<C>)),
        (bpf_func_id_BPF_FUNC_probe_read_user_str, EbpfHelperImpl(bpf_probe_read_user_str::<C>)),
        (bpf_func_id_BPF_FUNC_ringbuf_discard, EbpfHelperImpl(bpf_ringbuf_discard::<C>)),
        (bpf_func_id_BPF_FUNC_ringbuf_reserve, EbpfHelperImpl(bpf_ringbuf_reserve::<C>)),
        (bpf_func_id_BPF_FUNC_ringbuf_submit, EbpfHelperImpl(bpf_ringbuf_submit::<C>)),
        (bpf_func_id_BPF_FUNC_spin_lock, EbpfHelperImpl(bpf_spin_lock::<C>)),
        (bpf_func_id_BPF_FUNC_spin_unlock, EbpfHelperImpl(bpf_spin_unlock::<C>)),
        (bpf_func_id_BPF_FUNC_trace_printk, EbpfHelperImpl(bpf_trace_printk::<C>)),
        (bpf_func_id_BPF_FUNC_get_smp_processor_id, EbpfHelperImpl(bpf_get_smp_processor_id::<C>)),
    ]
    .into_iter()
}

/// Returns helper implementations that depend on `CurrentTask`.
fn get_current_task_helpers<C: CurrentTaskProgramContext>()
-> impl Iterator<Item = (u32, EbpfHelperImpl<C>)> {
    [
        (bpf_func_id_BPF_FUNC_get_current_uid_gid, EbpfHelperImpl(bpf_get_current_uid_gid::<C>)),
        (bpf_func_id_BPF_FUNC_get_current_pid_tgid, EbpfHelperImpl(bpf_get_current_pid_tgid::<C>)),
    ]
    .into_iter()
}

// Trait for `EbpfProgramContext` implementations that are used for
// `BPF_PROG_TYPE_CGROUP_SOCK` programs.
pub trait CgroupSockProgramContext:
    MapsProgramContext
    + SocketCookieProgramContext
    + CurrentTaskProgramContext
    + SkStorageProgramContext
{
    fn get_helpers() -> HelperSet<Self> {
        [
            (bpf_func_id_BPF_FUNC_get_netns_cookie, EbpfHelperImpl(bpf_get_netns_cookie::<Self>)),
            (bpf_func_id_BPF_FUNC_get_socket_cookie, EbpfHelperImpl(bpf_get_socket_cookie::<Self>)),
            (bpf_func_id_BPF_FUNC_sk_storage_get, EbpfHelperImpl(bpf_sk_storage_get::<Self>)),
        ]
        .into_iter()
        .chain(get_common_helpers())
        .chain(get_current_task_helpers())
        .collect()
    }
}

// Trait for `EbpfProgramContext` implementations that are used for
// `BPF_PROG_TYPE_CGROUP_SOCKADDR` programs.
pub trait CgroupSockAddrProgramContext:
    MapsProgramContext
    + SocketCookieProgramContext
    + CurrentTaskProgramContext
    + SkStorageProgramContext
    + SkLookupProgramContext
{
    fn get_helpers() -> HelperSet<Self> {
        [
            (bpf_func_id_BPF_FUNC_get_netns_cookie, EbpfHelperImpl(bpf_get_netns_cookie::<Self>)),
            (bpf_func_id_BPF_FUNC_get_socket_cookie, EbpfHelperImpl(bpf_get_socket_cookie::<Self>)),
            (bpf_func_id_BPF_FUNC_sk_storage_get, EbpfHelperImpl(bpf_sk_storage_get::<Self>)),
            (bpf_func_id_BPF_FUNC_sk_lookup_tcp, EbpfHelperImpl(bpf_sk_lookup_tcp::<Self>)),
            (bpf_func_id_BPF_FUNC_sk_lookup_udp, EbpfHelperImpl(bpf_sk_lookup_udp::<Self>)),
            (bpf_func_id_BPF_FUNC_sk_release, EbpfHelperImpl(bpf_sk_release::<Self>)),
        ]
        .into_iter()
        .chain(get_common_helpers())
        .chain(get_current_task_helpers())
        .collect()
    }
}

// Trait for `EbpfProgramContext` implementations that are used for
// `BPF_PROG_TYPE_CGROUP_SOCKOPT` programs.
pub trait CgroupSockOptProgramContext:
    MapsProgramContext + CurrentTaskProgramContext + ReturnValueProgramContext + SkStorageProgramContext
{
    fn get_helpers() -> HelperSet<Self> {
        [
            (bpf_func_id_BPF_FUNC_get_netns_cookie, EbpfHelperImpl(bpf_get_netns_cookie::<Self>)),
            (bpf_func_id_BPF_FUNC_set_retval, EbpfHelperImpl(bpf_set_retval::<Self>)),
            (bpf_func_id_BPF_FUNC_get_retval, EbpfHelperImpl(bpf_get_retval::<Self>)),
            (bpf_func_id_BPF_FUNC_sk_storage_get, EbpfHelperImpl(bpf_sk_storage_get::<Self>)),
        ]
        .into_iter()
        .chain(get_common_helpers())
        .chain(get_current_task_helpers())
        .collect()
    }
}

// Trait for `EbpfProgramContext` implementations that are used for
// `BPF_PROG_TYPE_SOCKET_FILTER` programs.
pub trait SocketFilterProgramContext:
    MapsProgramContext + SocketCookieProgramContext + SkBuffProgramContext
{
    fn get_helpers() -> HelperSet<Self> {
        vec![
            (bpf_func_id_BPF_FUNC_get_netns_cookie, EbpfHelperImpl(bpf_get_netns_cookie::<Self>)),
            (bpf_func_id_BPF_FUNC_get_socket_uid, EbpfHelperImpl(bpf_get_socket_uid::<Self>)),
            (bpf_func_id_BPF_FUNC_get_socket_cookie, EbpfHelperImpl(bpf_get_socket_cookie::<Self>)),
            (bpf_func_id_BPF_FUNC_skb_load_bytes, EbpfHelperImpl(bpf_skb_load_bytes::<Self>)),
            (
                bpf_func_id_BPF_FUNC_skb_load_bytes_relative,
                EbpfHelperImpl(bpf_skb_load_bytes_relative::<Self>),
            ),
        ]
        .into_iter()
        .chain(get_common_helpers())
        .collect()
    }
}

// Trait for `EbpfProgramContext` implementations that are used for
// `BPF_PROG_TYPE_TRACEPOINT` programs.
pub trait TracepointProgramContext: MapsProgramContext + CurrentTaskProgramContext {
    fn get_helpers() -> HelperSet<Self> {
        get_common_helpers().chain(get_current_task_helpers()).collect()
    }
}

// Trait for `EbpfProgramContext` implementations that are used for
// `BPF_PROG_TYPE_CGROUP_SKB` programs.
pub trait CgroupSkbProgramContext:
    MapsProgramContext
    + SocketCookieProgramContext
    + SkBuffProgramContext
    + SkStorageProgramContext
    + SkLookupProgramContext
{
    fn get_helpers() -> HelperSet<Self> {
        vec![
            (bpf_func_id_BPF_FUNC_get_netns_cookie, EbpfHelperImpl(bpf_get_netns_cookie::<Self>)),
            (bpf_func_id_BPF_FUNC_get_socket_uid, EbpfHelperImpl(bpf_get_socket_uid::<Self>)),
            (bpf_func_id_BPF_FUNC_get_socket_cookie, EbpfHelperImpl(bpf_get_socket_cookie::<Self>)),
            (bpf_func_id_BPF_FUNC_skb_load_bytes, EbpfHelperImpl(bpf_skb_load_bytes::<Self>)),
            (
                bpf_func_id_BPF_FUNC_skb_load_bytes_relative,
                EbpfHelperImpl(bpf_skb_load_bytes_relative::<Self>),
            ),
            (bpf_func_id_BPF_FUNC_sk_storage_get, EbpfHelperImpl(bpf_sk_storage_get::<Self>)),
            (bpf_func_id_BPF_FUNC_sk_lookup_tcp, EbpfHelperImpl(bpf_sk_lookup_tcp::<Self>)),
            (bpf_func_id_BPF_FUNC_sk_lookup_udp, EbpfHelperImpl(bpf_sk_lookup_udp::<Self>)),
            (bpf_func_id_BPF_FUNC_sk_release, EbpfHelperImpl(bpf_sk_release::<Self>)),
            (bpf_func_id_BPF_FUNC_sk_fullsock, EbpfHelperImpl(bpf_sk_fullsock::<Self>)),
        ]
        .into_iter()
        .chain(get_common_helpers())
        .collect()
    }
}

/// Macro used to declare program type for a `EbpfProgramContext` implementation.
/// Implements `StaticHelperSet` trait for the context type.
///
/// # Example
///
/// The following example declares that `MyEbpfProgramContext` is used to run
/// socket filter programs:
///
/// ```
/// ebpf_program_context_type!(MyEbpfProgramContext, SocketFilterProgramContext);
/// ```
#[macro_export]
macro_rules! ebpf_program_context_type {
    ($context:ty, $subtrait:ty) => {
        impl $subtrait for $context {}
        ebpf::static_helper_set!($context, <$context as $subtrait>::get_helpers());
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{Map, PinnedMap};
    use ebpf::{BpfValue, EbpfProgramContext, FromBpfValue, MapFlags, MapSchema};
    use linux_uapi::{BPF_SK_STORAGE_GET_F_CREATE, bpf_map_type_BPF_MAP_TYPE_SK_STORAGE};

    struct MockSocket {
        cookie: u64,
    }
    impl HasSocketCookie for MockSocket {
        fn get_socket_cookie(&self) -> Option<u64> {
            Some(self.cookie)
        }
    }
    impl<'a> FromBpfValue<TestRunContext<'a>> for MockSocket {
        unsafe fn from_bpf_value(_context: &mut TestRunContext<'a>, value: BpfValue) -> Self {
            Self { cookie: value.as_u64() }
        }
    }

    #[derive(Default)]
    struct TestRunContext<'a> {
        accessed_maps: Vec<*const Map>,
        map_refs: Vec<MapValueRef<'a>>,
        ringbuf_reservations: crate::maps::RingBufferReservations<'a>,
    }
    impl<'a> BpfSockContext for TestRunContext<'a> {
        type BpfSockRef = MockSocket;
    }
    impl<'a> MapsContext<'a> for TestRunContext<'a> {
        fn on_map_access(&mut self, map: &Map) {
            self.accessed_maps.push(map as *const Map);
        }
        fn add_value_ref(&mut self, map_ref: MapValueRef<'a>) {
            self.map_refs.push(map_ref);
        }
        fn ringbuf_reservations(&mut self) -> &mut RingBufferReservations<'a> {
            &mut self.ringbuf_reservations
        }
    }

    struct TestContext;
    impl EbpfProgramContext for TestContext {
        type RunContext<'a> = TestRunContext<'a>;
        type Packet<'a> = ();
        type Arg1<'a> = ();
        type Arg2<'a> = ();
        type Arg3<'a> = ();
        type Arg4<'a> = ();
        type Arg5<'a> = ();
        type Map = PinnedMap;
    }

    #[fuchsia::test]
    fn test_sk_storage_get_uaf() {
        let schema = MapSchema {
            map_type: bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
            key_size: 4,
            value_size: 8,
            max_entries: 0,
            flags: MapFlags::NoPrealloc,
        };
        let map = Map::new(schema, "test").unwrap();
        let map_value = BpfValue::from(&*map as *const Map);

        let mut context = TestRunContext::default();

        // 1. Create entry for socket 42
        let sk_value1 = BpfValue::from(42u64);
        let init_value1 = [0x11u8; 8];
        let init_value_ptr1 = BpfValue::from(init_value1.as_ptr());
        let flags = BpfValue::from(BPF_SK_STORAGE_GET_F_CREATE as u64);

        let ptr1 = bpf_sk_storage_get::<TestContext>(
            &mut context,
            map_value,
            sk_value1,
            init_value_ptr1,
            flags,
            BpfValue::default(),
        );
        assert!(!ptr1.is_zero());

        // Verify initial value
        // SAFETY: ptr1 is a valid pointer to the map value.
        unsafe {
            assert_eq!(*(ptr1.as_ptr::<u64>()), 0x1111111111111111);
        }

        // 2. Delete entry for socket 42 from map
        let key_bytes = 42u64.to_ne_bytes();
        map.delete(&key_bytes).unwrap();

        // 3. Create entry for socket 43
        // If UAF exists, this should reuse the same memory block because it was freed.
        let sk_value2 = BpfValue::from(43u64);
        let init_value2 = [0x22u8; 8];
        let init_value_ptr2 = BpfValue::from(init_value2.as_ptr());

        let ptr2 = bpf_sk_storage_get::<TestContext>(
            &mut context,
            map_value,
            sk_value2,
            init_value_ptr2,
            flags,
            BpfValue::default(),
        );
        assert!(!ptr2.is_zero());

        // We want to assert that the value at ptr1 has NOT changed, which means it was not reused.
        // This assertion will FAIL without the fix (UAF occurs,
        // ptr1's memory is overwritten with ptr2's init value),
        // and PASS with the fix (ptr1's memory is kept alive).
        // SAFETY: ptr1 points to memory that is kept alive by the reference in `context`.
        unsafe {
            assert_eq!(*(ptr1.as_ptr::<u64>()), 0x1111111111111111);
        }
    }

    #[fuchsia::test]
    fn test_sk_storage_get_uaf_query() {
        let schema = MapSchema {
            map_type: bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
            key_size: 4,
            value_size: 8,
            max_entries: 0,
            flags: MapFlags::NoPrealloc,
        };
        let map = Map::new(schema, "test").unwrap();
        let map_value = BpfValue::from(&*map as *const Map);

        let mut context = TestRunContext::default();

        // 1. Create entry for socket 42
        let sk_value1 = BpfValue::from(42u64);
        let init_value1 = [0x11u8; 8];
        let init_value_ptr1 = BpfValue::from(init_value1.as_ptr());
        let flags = BpfValue::from(BPF_SK_STORAGE_GET_F_CREATE as u64);

        let ptr1 = bpf_sk_storage_get::<TestContext>(
            &mut context,
            map_value,
            sk_value1,
            init_value_ptr1,
            flags,
            BpfValue::default(),
        );
        assert!(!ptr1.is_zero());

        // Clear context to simulate that we don't hold the creation
        // reference anymore. The map still holds the reference.
        context.map_refs.clear();

        // 2. Query entry for socket 42 (without CREATE flag)
        let ptr1_query = bpf_sk_storage_get::<TestContext>(
            &mut context,
            map_value,
            sk_value1,
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert_eq!(ptr1.as_u64(), ptr1_query.as_u64());

        // 3. Delete entry for socket 42 from map
        let key_bytes = 42u64.to_ne_bytes();
        map.delete(&key_bytes).unwrap();

        // 4. Create entry for socket 43
        // If UAF exists, this should reuse the same memory block
        // because it was freed.
        let sk_value2 = BpfValue::from(43u64);
        let init_value2 = [0x22u8; 8];
        let init_value_ptr2 = BpfValue::from(init_value2.as_ptr());

        let ptr2 = bpf_sk_storage_get::<TestContext>(
            &mut context,
            map_value,
            sk_value2,
            init_value_ptr2,
            flags,
            BpfValue::default(),
        );
        assert!(!ptr2.is_zero());

        // We want to assert that the value at ptr1_query has NOT
        // changed.
        // SAFETY: ptr1_query points to memory that is kept alive by
        // the reference in `context` (from the query).
        unsafe {
            assert_eq!(*(ptr1_query.as_ptr::<u64>()), 0x1111111111111111);
        }
    }

    /// Regression test: the verifier models the probe_read_user{,_str}
    /// destination as written (`output: true`), but the runtime helpers are
    /// stubs. They must zero the destination so a program cannot read back
    /// uninitialized executor memory. Without the fix the sentinel bytes below
    /// survive the call.
    ///
    /// TODO("https://fxbug.dev/534354547","https://fxbug.dev/534355539"): Replace
    /// these tests when the real helpers are implemented.
    #[fuchsia::test]
    fn test_probe_read_user_zeroes_destination() {
        let mut context = TestRunContext::default();

        // Stand in for stale executor-stack memory with a non-zero sentinel.
        let mut dst = [0xAAu8; 8];
        let ret = bpf_probe_read_user::<TestContext>(
            &mut context,
            BpfValue::from(dst.as_mut_ptr()),
            BpfValue::from(dst.len() as u64),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert_eq!(ret.as_u64(), 0);
        assert_eq!(dst, [0u8; 8], "probe_read_user left the destination uninitialized");

        let mut dst_str = [0xBBu8; 8];
        let _ = bpf_probe_read_user_str::<TestContext>(
            &mut context,
            BpfValue::from(dst_str.as_mut_ptr()),
            BpfValue::from(dst_str.len() as u64),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert_eq!(dst_str, [0u8; 8], "probe_read_user_str left the destination uninitialized");
    }

    #[fuchsia::test]
    fn test_ringbuf_reserve_submit_discard() {
        let schema = MapSchema {
            map_type: bpf_map_type_BPF_MAP_TYPE_RINGBUF,
            key_size: 0,
            value_size: 0,
            max_entries: zx::system_get_page_size(),
            flags: MapFlags::empty(),
        };
        let map1 = Map::new(schema.clone(), "test_rb1").unwrap();
        let map2 = Map::new(schema, "test_rb2").unwrap();
        let map1_ptr: *const Map = &*map1;
        let map2_ptr: *const Map = &*map2;
        let map1_val = BpfValue::from(map1_ptr);
        let map2_val = BpfValue::from(map2_ptr);

        let mut context = TestRunContext::default();

        let data1 = bpf_ringbuf_reserve::<TestContext>(
            &mut context,
            map1_val,
            BpfValue::from(16u64),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert!(!data1.is_zero());
        assert_eq!(std::mem::take(&mut context.accessed_maps), [map1_ptr]);

        let data2 = bpf_ringbuf_reserve::<TestContext>(
            &mut context,
            map2_val,
            BpfValue::from(16u64),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert!(!data2.is_zero());
        assert_eq!(std::mem::take(&mut context.accessed_maps), [map2_ptr]);

        let data3 = bpf_ringbuf_reserve::<TestContext>(
            &mut context,
            map1_val,
            BpfValue::from(16u64),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert!(!data3.is_zero());
        assert_eq!(std::mem::take(&mut context.accessed_maps), [map1_ptr]);

        assert_eq!(map1.can_read(), Some(false));
        assert_eq!(map2.can_read(), Some(false));

        // Submit/discard out of reservation order to exercise swap_remove.
        bpf_ringbuf_discard::<TestContext>(
            &mut context,
            data2,
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert_eq!(std::mem::take(&mut context.accessed_maps), [map2_ptr]);
        assert_eq!(map2.can_read(), Some(true));
        let page_size = zx::system_get_page_size() as u64;
        let mut hdr_len = [0u8; 4];
        map2.vmo().read(&mut hdr_len, 3 * page_size).unwrap();
        assert_eq!(u32::from_ne_bytes(hdr_len), 16 | linux_uapi::BPF_RINGBUF_DISCARD_BIT);

        bpf_ringbuf_submit::<TestContext>(
            &mut context,
            data1,
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert_eq!(std::mem::take(&mut context.accessed_maps), [map1_ptr]);
        assert_eq!(map1.can_read(), Some(true));

        bpf_ringbuf_discard::<TestContext>(
            &mut context,
            data3,
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert_eq!(std::mem::take(&mut context.accessed_maps), [map1_ptr]);
        assert!(context.ringbuf_reservations.is_empty());
    }

    #[fuchsia::test]
    fn test_ringbuf_duplicate_data_addr() {
        let page_size = zx::system_get_page_size() as usize;
        let schema = MapSchema {
            map_type: bpf_map_type_BPF_MAP_TYPE_RINGBUF,
            key_size: 0,
            value_size: 0,
            max_entries: page_size as u32,
            flags: MapFlags::empty(),
        };
        let map = Map::new(schema, "test_rb_dup").unwrap();
        let map_val = BpfValue::from(&*map as *const Map);
        let mut context = TestRunContext::default();

        // Reserve the entire buffer (`page_size - 8` bytes + 8-byte header) so
        // `producer_position` advances by `page_size` and wraps back to offset 0.
        let data1 = bpf_ringbuf_reserve::<TestContext>(
            &mut context,
            map_val,
            BpfValue::from((page_size - 8) as u64),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert!(!data1.is_zero());

        // Simulate userspace advancing `consumer_position` (page 1) mid-program.
        map.vmo().write(&(page_size as u64).to_ne_bytes(), page_size as u64).unwrap();

        let data2 = bpf_ringbuf_reserve::<TestContext>(
            &mut context,
            map_val,
            BpfValue::from(16u64),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert_eq!(data2.as_usize(), data1.as_usize());

        bpf_ringbuf_submit::<TestContext>(
            &mut context,
            data1,
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert!(!context.ringbuf_reservations.is_empty());

        bpf_ringbuf_discard::<TestContext>(
            &mut context,
            data2,
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
            BpfValue::default(),
        );
        assert!(context.ringbuf_reservations.is_empty());
    }

    #[fuchsia::test]
    fn test_ringbuf_reserve_failures_do_not_leak() {
        let page_size = zx::system_get_page_size() as u32;
        let schema = MapSchema {
            map_type: bpf_map_type_BPF_MAP_TYPE_RINGBUF,
            key_size: 0,
            value_size: 0,
            max_entries: page_size,
            flags: MapFlags::empty(),
        };
        let map = Map::new(schema, "test_rb_fail").unwrap();
        let map_val = BpfValue::from(&*map as *const Map);
        let mut context = TestRunContext::default();

        // Non-zero flags.
        assert!(
            bpf_ringbuf_reserve::<TestContext>(
                &mut context,
                map_val,
                BpfValue::from(16u64),
                BpfValue::from(1u64),
                BpfValue::default(),
                BpfValue::default(),
            )
            .is_zero()
        );
        // Size > max_entries.
        assert!(
            bpf_ringbuf_reserve::<TestContext>(
                &mut context,
                map_val,
                BpfValue::from(u64::from(page_size) + 1),
                BpfValue::default(),
                BpfValue::default(),
                BpfValue::default(),
            )
            .is_zero()
        );
        // Size > u32::MAX.
        assert!(
            bpf_ringbuf_reserve::<TestContext>(
                &mut context,
                map_val,
                BpfValue::from(u64::from(u32::MAX) + 1),
                BpfValue::default(),
                BpfValue::default(),
                BpfValue::default(),
            )
            .is_zero()
        );

        assert!(context.ringbuf_reservations.is_empty());
    }

    #[fuchsia::test]
    fn test_ringbuf_many_concurrent_reservations() {
        let page_size = zx::system_get_page_size() as u32;
        let schema = MapSchema {
            map_type: bpf_map_type_BPF_MAP_TYPE_RINGBUF,
            key_size: 0,
            value_size: 0,
            max_entries: page_size,
            flags: MapFlags::empty(),
        };
        let map = Map::new(schema, "test_rb_many").unwrap();
        let map_val = BpfValue::from(&*map as *const Map);
        let mut context = TestRunContext::default();

        // Reserve more than 4 entries to exercise SmallVec spilling to the heap.
        let mut addrs = Vec::new();
        for _ in 0..6 {
            let addr = bpf_ringbuf_reserve::<TestContext>(
                &mut context,
                map_val,
                BpfValue::from(16u64),
                BpfValue::default(),
                BpfValue::default(),
                BpfValue::default(),
            );
            assert!(!addr.is_zero());
            addrs.push(addr);
        }

        for addr in addrs {
            bpf_ringbuf_submit::<TestContext>(
                &mut context,
                addr,
                BpfValue::default(),
                BpfValue::default(),
                BpfValue::default(),
                BpfValue::default(),
            );
        }
        assert!(context.ringbuf_reservations.is_empty());
    }
}
