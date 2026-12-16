// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host [`netstack3_core::BindingsContext`] implementation for `ffx tether`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::fmt;
use std::marker::PhantomData;
use std::net::{IpAddr, SocketAddr};
use std::num::{NonZeroU16, NonZeroU64, NonZeroUsize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant as StdInstant};

use fuchsia_sync::{Mutex, RawMutex, RawRwLock};
use log::warn;
use net_types::UnicastAddr;
use net_types::ip::{Ip, IpAddress as _, IpVersion as NetIpVersion};
use netstack3_core::device::{
    DeviceBufferBindingsTypes, DeviceClassMatcher, DeviceId, DeviceIdAndNameMatcher,
    DeviceLayerEventDispatcher, DeviceLayerStateTypes, DeviceSendFrameError, EthernetDeviceEvent,
    EthernetDeviceId, EthernetLinkDevice, LoopbackDeviceId, PureIpDeviceId,
    ReceiveQueueBindingsContext, TransmitQueueBindingsContext, TxBufferAllocator, WeakDeviceId,
};
use netstack3_core::device_socket::{
    DeviceSocketBindingsContext, DeviceSocketTypes, Frame, ReceiveFrameError, SocketId,
};
use netstack3_core::error::AddressResolutionFailed;
use netstack3_core::filter::{
    BindingsPacketMatcher, DualStackSocketLookup, FilterIpExt, FilterIpPacket,
    FilterPacketMetadata, Interfaces, PacketType, SocketEgressFilterResult, SocketInfo,
    SocketIngressFilterResult, SocketOpsFilter, SocketOpsFilterBindingContext,
};
use netstack3_core::icmp::{
    IcmpEchoBindingsContext, IcmpEchoBindingsTypes, IcmpSocketId, ReceiveIcmpEchoError,
};
use netstack3_core::inspect::{InspectableValue, Inspector};
use netstack3_core::ip::{
    IpDeviceEvent, IpLayerEvent, IpRoutingBindingsTypes, MarkDomain, Marks, MarksBindingsContext,
    RawIpSocketId, RawIpSocketsBindingsContext, RawIpSocketsBindingsTypes, ReceivePacketError,
    RouterAdvertisementEvent,
};
use netstack3_core::neighbor::{self, LinkResolutionContext, LinkResolutionNotifier};
use netstack3_core::sync::{DynDebugReferences, RcNotifier, RemoveResourceResultWithContext};
use netstack3_core::tcp::{
    AcceptQueueChange, Buffer, BufferLimits, BufferSizes, FragmentedPayload, IntoBuffers,
    ListenerNotifier, Payload, ReceiveBuffer, SendBuffer, TcpBindingsTypes, TcpSettings,
    TcpSocketDestructionContext, TcpSocketDiagnostics,
};
use netstack3_core::types::BufferSizeSettings;
use netstack3_core::udp::{
    ReceiveUdpError, UdpBindingsTypes, UdpPacketMeta, UdpReceiveBindingsContext, UdpSocketId,
};
use netstack3_core::{
    AtomicInstant, BindingsSyncTypes, BootTimer, ChecksumOffloadResult, CoreTxMetadata,
    DeferredResourceRemovalContext, EventContext, GsoInfo, Instant, InstantBindingsTypes,
    InstantContext, IpExt, MatcherBindingsTypes, MonotonicTimer, PendingDatagramSocketError,
    ReferenceNotifiers, RngContext, SettingsContext, SocketDiagnosticsSeed, TimerBindingsTypes,
    TimerContext, TimerId, TimerType, TxMetadataBindingsTypes, WakeTimer,
};
use packet::{Buf, BufferMut, FragmentedByteSlice};
use rand::rngs::SysRng;
use rand::{TryCryptoRng, TryRng};
use tokio::sync::{Notify, mpsc, oneshot};
use zerocopy::SplitByteSlice;

use crate::transport::{IpFrame, IpVersion};

/// Default per-TCP-socket receive and send buffer size.
pub const TCP_BUFFER_SIZE: NonZeroUsize = NonZeroUsize::new(256 * 1024).unwrap();

/// Minimum configurable TCP receive and send buffer size.
const TCP_MIN_BUFFER_SIZE: NonZeroUsize = NonZeroUsize::new(4 * 1024).unwrap();

/// Maximum configurable TCP receive and send buffer size.
const TCP_MAX_BUFFER_SIZE: NonZeroUsize = NonZeroUsize::new(16 << 20).unwrap();

/// Sampling interval for warnings logged when outbound host TX frames are
/// dropped under link congestion.
const TX_DROP_WARN_SAMPLE_INTERVAL: u64 = 1024;

/// Initial consecutive blocked-egress warnings logged per matcher rule before
/// sampling takes effect.
const BLOCKED_WARN_INITIAL_BURST: u64 = 16;

/// Sampling interval for blocked-egress warnings after the initial burst.
const BLOCKED_WARN_SAMPLE_INTERVAL: u64 = 1024;

static PROCESS_EPOCH: OnceLock<StdInstant> = OnceLock::new();

fn process_epoch() -> StdInstant {
    *PROCESS_EPOCH.get_or_init(StdInstant::now)
}

/// Monotonic host instant represented as nanoseconds since process start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostInstant(u64);

impl HostInstant {
    pub fn now() -> Self {
        let elapsed = StdInstant::now().saturating_duration_since(process_epoch());
        let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        Self(nanos)
    }

    pub fn duration_until(self, later: Self) -> Duration {
        Duration::from_nanos(later.0.saturating_sub(self.0))
    }
}

impl InspectableValue for HostInstant {
    fn record<I: Inspector>(&self, name: &str, inspector: &mut I) {
        inspector.record_uint(name, self.0);
    }
}

impl Instant for HostInstant {
    fn checked_duration_since(&self, earlier: Self) -> Option<Duration> {
        self.0.checked_sub(earlier.0).map(Duration::from_nanos)
    }

    fn checked_add(&self, duration: Duration) -> Option<Self> {
        let add = u64::try_from(duration.as_nanos()).ok()?;
        self.0.checked_add(add).map(Self)
    }

    fn saturating_add(&self, duration: Duration) -> Self {
        let add = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        Self(self.0.saturating_add(add))
    }

    fn checked_sub(&self, duration: Duration) -> Option<Self> {
        let sub = u64::try_from(duration.as_nanos()).ok()?;
        self.0.checked_sub(sub).map(Self)
    }
}

/// Atomic wrapper around [`HostInstant`].
#[derive(Debug)]
pub struct AtomicHostInstant(AtomicU64);

impl AtomicInstant<HostInstant> for AtomicHostInstant {
    fn new(instant: HostInstant) -> Self {
        Self(AtomicU64::new(instant.0))
    }

    fn load(&self, ordering: Ordering) -> HostInstant {
        HostInstant(self.0.load(ordering))
    }

    fn store(&self, instant: HostInstant, ordering: Ordering) {
        self.0.store(instant.0, ordering);
    }

    fn store_max(&self, instant: HostInstant, ordering: Ordering) {
        let _ = self.0.fetch_max(instant.0, ordering);
    }
}

/// [`netstack3_core::sync::Once`] backed by [`std::sync::Once`].
#[derive(Default)]
pub struct StdOnce(std::sync::Once);

impl fmt::Debug for StdOnce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdOnce").field("completed", &self.0.is_completed()).finish()
    }
}

// SAFETY: `std::sync::Once` upholds all synchronization and single-execution
// guarantees required by `netstack3_core::sync::Once`.
unsafe impl netstack3_core::sync::Once for StdOnce {
    #[inline]
    fn once(&self, f: impl FnOnce()) {
        self.0.call_once(f);
    }

    #[inline]
    fn is_completed(&self) -> bool {
        self.0.is_completed()
    }
}

/// Cryptographically secure host RNG backed by OS randomness (`SysRng`).
#[derive(Debug, Default)]
pub struct HostSysRng;

impl TryRng for HostSysRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(SysRng.try_next_u32().expect("OS RNG failed"))
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(SysRng.try_next_u64().expect("OS RNG failed"))
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        SysRng.try_fill_bytes(dest).expect("OS RNG failed");
        Ok(())
    }
}

impl TryCryptoRng for HostSysRng {}

/// Device identifier for the embedded host Netstack3 `PureIpDevice`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostDeviceId {
    pub id: NonZeroU64,
    pub name: String,
}

impl fmt::Display for HostDeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", self.name, self.id)
    }
}

impl DeviceIdAndNameMatcher for HostDeviceId {
    fn id_matches(&self, id: &NonZeroU64) -> bool {
        self.id == *id
    }

    fn name_matches(&self, name: &str) -> bool {
        self.name == name
    }
}

/// External device state satisfying [`DeviceClassMatcher`].
#[derive(Debug, Default, Clone, Copy)]
pub struct HostDeviceState;

impl DeviceClassMatcher<()> for HostDeviceState {
    fn device_class_matches(&self, _device_class: &()) -> bool {
        true
    }
}

/// Simple heap-backed `Buf<Vec<u8>>` allocator for `PureIpDevice` TX.
#[derive(Debug, Default)]
pub struct VecBufAllocator;

impl TxBufferAllocator<Buf<Vec<u8>>> for VecBufAllocator {
    type Error = Infallible;

    fn alloc(&mut self, len: usize, _queue_len: usize) -> Result<Buf<Vec<u8>>, Self::Error> {
        Ok(Buf::new(vec![0u8; len], ..))
    }
}

/// External `netstack3_filter` packet matcher attached to `Action::Drop` rules
/// to record telemetry and rate-limited logs for blocked egress destinations
/// once the preceding address/transport matchers have matched.
#[derive(Debug, Clone)]
pub struct HostPacketMatcher {
    counter: Arc<AtomicU64>,
    rule_hits: Arc<AtomicU64>,
    rule_name: Arc<str>,
}

impl HostPacketMatcher {
    pub fn count_blocked(counter: Arc<AtomicU64>, rule_name: impl Into<Arc<str>>) -> Self {
        Self { counter, rule_hits: Arc::new(AtomicU64::new(0)), rule_name: rule_name.into() }
    }

    fn should_log_warn(hit_count: u64) -> bool {
        hit_count <= BLOCKED_WARN_INITIAL_BURST || hit_count % BLOCKED_WARN_SAMPLE_INTERVAL == 0
    }
}

impl InspectableValue for HostPacketMatcher {
    fn record<I: Inspector>(&self, name: &str, inspector: &mut I) {
        inspector.record_str(name, &self.rule_name);
    }
}

impl<D> BindingsPacketMatcher<D> for HostPacketMatcher {
    fn matches<I: FilterIpExt, P: FilterIpPacket<I>>(
        &self,
        packet: &P,
        _interfaces: Interfaces<'_, D>,
        _meta: &impl FilterPacketMetadata,
    ) -> bool {
        self.counter.fetch_add(1, Ordering::Relaxed);
        let hit = self.rule_hits.fetch_add(1, Ordering::Relaxed) + 1;
        if Self::should_log_warn(hit) {
            warn!(
                "target attempted blocked egress packet to {} (rule: {}, hits: {hit})",
                packet.dst_addr(),
                self.rule_name
            );
        }
        true
    }
}

/// Pass-through socket ops filter.
#[derive(Debug, Clone, Copy)]
pub struct PassThroughSocketOpsFilter;

impl SocketOpsFilter<DeviceId<HostBindingsCtx>> for PassThroughSocketOpsFilter {
    fn on_egress<I: FilterIpExt, P: FilterIpPacket<I>>(
        &self,
        _packet: &P,
        _device: &DeviceId<HostBindingsCtx>,
        _socket_info: SocketInfo,
        _marks: &Marks,
        _gso_info: Option<GsoInfo>,
        _socket_lookup: &mut dyn DualStackSocketLookup<DeviceId<HostBindingsCtx>>,
    ) -> SocketEgressFilterResult {
        SocketEgressFilterResult::Pass { congestion: false }
    }

    fn on_ingress(
        &self,
        _ip_version: NetIpVersion,
        _packet: FragmentedByteSlice<'_, &[u8]>,
        _header_len: usize,
        _device: &DeviceId<HostBindingsCtx>,
        _socket_info: SocketInfo,
        _marks: &Marks,
        _packet_type: PacketType,
        _gso_info: Option<GsoInfo>,
        _socket_lookup: &mut dyn DualStackSocketLookup<DeviceId<HostBindingsCtx>>,
    ) -> SocketIngressFilterResult {
        SocketIngressFilterResult::Accept
    }
}

/// Reference drop notifier backed by a Tokio oneshot channel that ignores
/// dropped receivers cleanly during shutdown.
pub struct HostReferenceNotifier<T>(Option<oneshot::Sender<T>>);

impl<T> fmt::Debug for HostReferenceNotifier<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostReferenceNotifier").field("pending", &self.0.is_some()).finish()
    }
}

impl<T: Send> RcNotifier<T> for HostReferenceNotifier<T> {
    fn notify(&mut self, data: T) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(data);
        }
    }
}

/// Receiver half of [`HostReferenceNotifier`].
pub struct HostReferenceReceiver<T> {
    receiver: oneshot::Receiver<T>,
}

impl<T> HostReferenceReceiver<T> {
    /// Awaits deferred resource destruction completion.
    pub async fn wait(self) -> Option<T> {
        self.receiver.await.ok()
    }
}

impl<T> fmt::Debug for HostReferenceReceiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostReferenceReceiver").finish_non_exhaustive()
    }
}

/// No-op link resolution notifier (`PureIpDevice` does not perform ARP/NDP).
#[derive(Debug)]
pub struct NoopLinkResolutionNotifier;

impl LinkResolutionNotifier<EthernetLinkDevice> for NoopLinkResolutionNotifier {
    type Observer = ();

    fn new() -> (Self, Self::Observer) {
        (Self, ())
    }

    fn notify(
        self,
        _result: Result<UnicastAddr<net_types::ethernet::Mac>, AddressResolutionFailed>,
    ) {
    }
}

/// Unique identifier for a timer registered in [`HostTimerWheel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostTimerId(u64);

/// Shared timer wheel storing scheduled Netstack3 timers and waking the async
/// timer driver whenever the earliest deadline changes.
pub struct HostTimerWheel<D = TimerId<HostBindingsCtx>> {
    next_id: AtomicU64,
    state: Mutex<TimerWheelState<D>>,
    wakeup: Notify,
}

impl<D> fmt::Debug for HostTimerWheel<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostTimerWheel")
            .field("scheduled_timers", &self.state.lock().by_id.len())
            .finish()
    }
}

struct TimerWheelState<D> {
    by_deadline: BTreeMap<(HostInstant, HostTimerId), D>,
    by_id: HashMap<HostTimerId, HostInstant>,
}

impl<D> Default for HostTimerWheel<D> {
    fn default() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            state: Mutex::new(TimerWheelState {
                by_deadline: BTreeMap::new(),
                by_id: HashMap::new(),
            }),
            wakeup: Notify::new(),
        }
    }
}

impl<D> HostTimerWheel<D> {
    fn allocate_id(&self) -> HostTimerId {
        HostTimerId(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    fn schedule(
        &self,
        id: HostTimerId,
        dispatch_id: D,
        deadline: HostInstant,
    ) -> Option<HostInstant> {
        let mut state = self.state.lock();
        let prev = state.by_id.insert(id, deadline);
        if let Some(prev_time) = prev {
            let _ = state.by_deadline.remove(&(prev_time, id));
        }
        let earliest_before = state.by_deadline.keys().next().map(|(t, _)| *t);
        let _ = state.by_deadline.insert((deadline, id), dispatch_id);
        let should_wake = earliest_before.is_none_or(|t| deadline < t);
        drop(state);
        if should_wake {
            self.wakeup.notify_one();
        }
        prev
    }

    fn cancel(&self, id: HostTimerId) -> Option<HostInstant> {
        let mut state = self.state.lock();
        let prev = state.by_id.remove(&id)?;
        let _ = state.by_deadline.remove(&(prev, id));
        Some(prev)
    }

    fn scheduled_instant(&self, id: HostTimerId) -> Option<HostInstant> {
        self.state.lock().by_id.get(&id).copied()
    }

    /// Pops all expired timers (deadline <= `now`) and returns the next future
    /// deadline, if any.
    pub fn pop_expired(&self, now: HostInstant) -> (Vec<(D, HostTimerId)>, Option<HostInstant>) {
        let mut state = self.state.lock();
        let mut expired = Vec::new();
        while let Some(&(deadline, id)) = state.by_deadline.keys().next() {
            if deadline > now {
                return (expired, Some(deadline));
            }
            if let Some(dispatch_id) = state.by_deadline.remove(&(deadline, id)) {
                let _ = state.by_id.remove(&id);
                expired.push((dispatch_id, id));
            }
        }
        (expired, None)
    }

    /// Clears all pending timers (used during clean teardown before dropping
    /// `StackState`, since `TimerId` may hold weak references).
    pub fn clear(&self) {
        let mut state = self.state.lock();
        state.by_deadline.clear();
        state.by_id.clear();
    }

    pub async fn wait_for_change(&self) {
        self.wakeup.notified().await;
    }
}

/// Handle to a single timer registered in [`HostTimerWheel`].
pub struct HostTimer<T> {
    id: HostTimerId,
    dispatch_id: TimerId<HostBindingsCtx>,
    wheel: Arc<HostTimerWheel>,
    _marker: PhantomData<fn() -> T>,
}

impl<T> fmt::Debug for HostTimer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostTimer").field("id", &self.id).finish()
    }
}

impl<T> Drop for HostTimer<T> {
    fn drop(&mut self) {
        let _ = self.wheel.cancel(self.id);
    }
}

/// UDP datagram delivered by `netstack3-core` with its original IP/UDP
/// addresses preserved in `UdpPacketMeta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedUdpDatagram {
    pub src: SocketAddr,
    pub orig_dst: SocketAddr,
    pub payload: Vec<u8>,
}

/// External bindings state attached to each `netstack3-core` UDP socket.
///
/// `HostNetstack` uses two distinct kinds of UDP sockets under this single
/// `UdpBindingsTypes::ExternalData` type:
/// - Long-lived receiver sockets (`:53` DNS and `:15002` UDP TPROXY) that
///   forward intercepted guest datagrams to proxy loops via `Receiver`.
/// - Cached `IP_TRANSPARENT` reply sockets bound to remote `orig_dst`
///   addresses solely to transmit upstream UDP replies back to the guest with
///   the original remote source address. Because guest ingress UDP is already
///   redirected by the TPROXY rules to the receiver sockets, reply sockets
///   never need to receive datagrams; `ReplyOnly` avoids allocating unused
///   per-destination channels.
#[derive(Debug, Clone)]
pub enum UdpSocketExternalData {
    /// Deliver received datagrams to the provided bounded channel.
    Receiver(mpsc::Sender<ReceivedUdpDatagram>),
    /// Send-only transparent reply socket; ignores any ingress delivery.
    ReplyOnly,
}

impl Default for UdpSocketExternalData {
    fn default() -> Self {
        Self::ReplyOnly
    }
}

/// ICMP echo reply delivered to an embedded `IcmpEchoSocketApi` socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedIcmpEchoReply {
    pub src_ip: IpAddr,
    pub dst_ip: IpAddr,
    pub id: u16,
    pub payload: Vec<u8>,
}

/// External bindings state attached to each `netstack3-core` ICMP echo socket.
#[derive(Debug, Default, Clone)]
pub struct IcmpEchoExternalData {
    pub reply_tx: Option<mpsc::Sender<ReceivedIcmpEchoReply>>,
}

/// Circular byte storage shared by [`HostReceiveBuffer`] and [`HostSendBuffer`].
#[derive(Debug)]
struct RingStorage {
    storage: Vec<u8>,
    head: usize,
    len: usize,
}

impl RingStorage {
    fn new(capacity: usize) -> Self {
        Self { storage: vec![0u8; capacity], head: 0, len: 0 }
    }

    fn capacity(&self) -> usize {
        self.storage.len()
    }

    fn len(&self) -> usize {
        self.len
    }

    fn available(&self) -> usize {
        self.storage.len() - self.len
    }

    fn write_at<P: Payload>(&mut self, offset: usize, data: &P) -> usize {
        let avail = self.available();
        if self.storage.is_empty() || offset >= avail {
            return 0;
        }
        let max_write = avail - offset;
        let to_write = data.len().min(max_write);
        if to_write == 0 {
            return 0;
        }
        let start = (self.head + self.len + offset) % self.storage.len();
        let first = to_write.min(self.storage.len() - start);
        data.partial_copy(0, &mut self.storage[start..start + first]);
        if to_write > first {
            data.partial_copy(first, &mut self.storage[0..to_write - first]);
        }
        to_write
    }

    fn make_readable(&mut self, count: usize) {
        debug_assert!(count <= self.available());
        self.len += count;
    }

    fn push_slice(&mut self, data: &[u8]) -> usize {
        let avail = self.available();
        let to_write = data.len().min(avail);
        if to_write == 0 || self.storage.is_empty() {
            return 0;
        }
        let start = (self.head + self.len) % self.storage.len();
        let first = to_write.min(self.storage.len() - start);
        self.storage[start..start + first].copy_from_slice(&data[..first]);
        if to_write > first {
            self.storage[..to_write - first].copy_from_slice(&data[first..to_write]);
        }
        self.len += to_write;
        to_write
    }

    fn read_into(&mut self, out: &mut [u8]) -> usize {
        let to_read = out.len().min(self.len);
        if to_read == 0 || self.storage.is_empty() {
            return 0;
        }
        let first = to_read.min(self.storage.len() - self.head);
        out[..first].copy_from_slice(&self.storage[self.head..self.head + first]);
        if to_read > first {
            out[first..to_read].copy_from_slice(&self.storage[..to_read - first]);
        }
        self.head = (self.head + to_read) % self.storage.len();
        self.len -= to_read;
        to_read
    }

    fn mark_read(&mut self, count: usize) {
        assert!(count <= self.len);
        self.len -= count;
        if !self.storage.is_empty() {
            self.head = (self.head + count) % self.storage.len();
        }
    }

    fn peek_slices(&self, offset: usize) -> [&[u8]; 2] {
        if self.storage.is_empty() || offset >= self.len {
            return [&[], &[]];
        }
        let start = (self.head + offset) % self.storage.len();
        let remaining = self.len - offset;
        let first = remaining.min(self.storage.len() - start);
        let second = remaining - first;
        [&self.storage[start..start + first], &self.storage[..second]]
    }
}

#[derive(Debug)]
struct SharedReceiveState {
    ring: RingStorage,
    eof: bool,
}

#[derive(Debug)]
struct SharedSendState {
    pending: VecDeque<u8>,
    in_flight_len: usize,
    capacity: usize,
    closed: bool,
}

/// Core-owned receive buffer half for TCP connections.
#[derive(Debug)]
pub struct HostReceiveBuffer {
    shared: Arc<Mutex<SharedReceiveState>>,
    notify: Arc<Notify>,
}

impl Drop for HostReceiveBuffer {
    fn drop(&mut self) {
        self.shared.lock().eof = true;
        self.notify.notify_waiters();
    }
}

impl Buffer for HostReceiveBuffer {
    fn limits(&self) -> BufferLimits {
        let state = self.shared.lock();
        BufferLimits { capacity: state.ring.capacity(), len: state.ring.len() }
    }

    fn target_capacity(&self) -> usize {
        self.shared.lock().ring.capacity()
    }

    fn request_capacity(&mut self, _size: usize) {}
}

impl ReceiveBuffer for HostReceiveBuffer {
    fn write_at<P: Payload>(&mut self, offset: usize, data: &P) -> usize {
        self.shared.lock().ring.write_at(offset, data)
    }

    fn make_readable(&mut self, count: usize, _has_outstanding: bool) {
        self.shared.lock().ring.make_readable(count);
        if count > 0 {
            self.notify.notify_one();
        }
    }
}

/// Core-owned send buffer half for TCP connections.
///
/// Maintains a local contiguous [`RingStorage`] for zero-copy `peek_with`
/// borrowing while pulling newly written bytes from [`SharedSendState`].
#[derive(Debug)]
pub struct HostSendBuffer {
    shared: Arc<Mutex<SharedSendState>>,
    space_notify: Arc<Notify>,
    ring: RingStorage,
}

impl HostSendBuffer {
    fn pull_pending(&mut self) {
        let mut state = self.shared.lock();
        while !state.pending.is_empty() && self.ring.available() > 0 {
            let (front, _) = state.pending.as_slices();
            let copied = self.ring.push_slice(front);
            if copied == 0 {
                break;
            }
            let _ = state.pending.drain(..copied);
        }
        state.in_flight_len = self.ring.len();
    }
}

impl Drop for HostSendBuffer {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.space_notify.notify_waiters();
    }
}

impl Buffer for HostSendBuffer {
    fn limits(&self) -> BufferLimits {
        let state = self.shared.lock();
        let total_len = (self.ring.len() + state.pending.len()).min(self.ring.capacity());
        BufferLimits { capacity: self.ring.capacity(), len: total_len }
    }

    fn target_capacity(&self) -> usize {
        self.ring.capacity()
    }

    fn request_capacity(&mut self, _size: usize) {}
}

impl SendBuffer for HostSendBuffer {
    type Payload<'a> = FragmentedPayload<'a, 2>;

    fn mark_read(&mut self, count: usize) {
        self.pull_pending();
        self.ring.mark_read(count);
        self.pull_pending();
        self.space_notify.notify_one();
    }

    fn peek_with<'a, F, R>(&'a mut self, offset: usize, f: F) -> R
    where
        F: FnOnce(Self::Payload<'a>) -> R,
    {
        self.pull_pending();
        let [first, second] = self.ring.peek_slices(offset);
        let payload = if second.is_empty() {
            if first.is_empty() {
                FragmentedPayload::new_empty()
            } else {
                FragmentedPayload::from_iter([first])
            }
        } else {
            FragmentedPayload::from_iter([first, second])
        };
        f(payload)
    }
}

/// Bindings-owned handle for reading guest bytes and writing host bytes with
/// bounded TCP window backpressure.
#[derive(Debug, Clone)]
pub struct HostTcpBuffers {
    rx_shared: Arc<Mutex<SharedReceiveState>>,
    rx_notify: Arc<Notify>,
    tx_shared: Arc<Mutex<SharedSendState>>,
    tx_space_notify: Arc<Notify>,
}

impl HostTcpBuffers {
    /// Reads available bytes, waiting asynchronously until either data arrives
    /// or the peer closes (returns `0` on EOF).
    pub async fn read_from_guest(&self, out: &mut [u8]) -> usize {
        if out.is_empty() {
            return 0;
        }
        loop {
            let notified = self.rx_notify.notified();
            {
                let mut state = self.rx_shared.lock();
                let n = state.ring.read_into(out);
                if n > 0 {
                    return n;
                }
                if state.eof {
                    return 0;
                }
            }
            notified.await;
        }
    }

    /// Writes bytes into the bounded send buffer, awaiting space under
    /// backpressure. Returns `None` if the core TCP connection closed.
    pub async fn write_to_guest(&self, data: &[u8]) -> Option<usize> {
        if data.is_empty() {
            return Some(0);
        }
        loop {
            let notified = self.tx_space_notify.notified();
            {
                let mut state = self.tx_shared.lock();
                if state.closed {
                    return None;
                }
                let used = state.in_flight_len + state.pending.len();
                let free = state.capacity.saturating_sub(used);
                if free > 0 {
                    let to_push = data.len().min(free);
                    state.pending.extend(&data[..to_push]);
                    return Some(to_push);
                }
            }
            notified.await;
        }
    }

    /// Marks the send half closed so post-FIN writes are rejected immediately
    /// and any blocked writers wake up.
    pub fn close_tx(&self) {
        self.tx_shared.lock().closed = true;
        self.tx_space_notify.notify_waiters();
    }
}

/// Listener accept-queue notifier or active client buffer provider for
/// `netstack3-core` TCP sockets.
#[derive(Debug, Clone)]
pub enum HostTcpSocketConfig {
    Listener { accept_notify: Arc<Notify> },
    ActiveClient { buffers_slot: Arc<Mutex<Option<HostTcpBuffers>>> },
}

impl HostTcpSocketConfig {
    pub fn listener(accept_notify: Arc<Notify>) -> Self {
        Self::Listener { accept_notify }
    }

    pub fn active_client(buffers_slot: Arc<Mutex<Option<HostTcpBuffers>>>) -> Self {
        Self::ActiveClient { buffers_slot }
    }
}

impl ListenerNotifier for HostTcpSocketConfig {
    fn accept_queue_changed(&mut self, change: AcceptQueueChange) {
        if let Self::Listener { accept_notify } = self {
            if matches!(change, AcceptQueueChange::ConnectionAdded { .. }) {
                accept_notify.notify_one();
            }
        }
    }
}

impl IntoBuffers<HostReceiveBuffer, HostSendBuffer> for HostTcpSocketConfig {
    fn into_buffers(self, buffer_sizes: BufferSizes) -> (HostReceiveBuffer, HostSendBuffer) {
        let (rx, tx, returned) = new_host_tcp_buffers(buffer_sizes);
        if let Self::ActiveClient { buffers_slot } = self {
            *buffers_slot.lock() = Some(returned);
        }
        (rx, tx)
    }
}

fn new_host_tcp_buffers(
    buffer_sizes: BufferSizes,
) -> (HostReceiveBuffer, HostSendBuffer, HostTcpBuffers) {
    let rx_cap = buffer_sizes.receive.max(TCP_BUFFER_SIZE.get());
    let tx_cap = buffer_sizes.send.max(TCP_BUFFER_SIZE.get());

    let rx_shared =
        Arc::new(Mutex::new(SharedReceiveState { ring: RingStorage::new(rx_cap), eof: false }));
    let rx_notify = Arc::new(Notify::new());

    let tx_shared = Arc::new(Mutex::new(SharedSendState {
        pending: VecDeque::new(),
        in_flight_len: 0,
        capacity: tx_cap,
        closed: false,
    }));
    let tx_space_notify = Arc::new(Notify::new());

    let rx_buf =
        HostReceiveBuffer { shared: Arc::clone(&rx_shared), notify: Arc::clone(&rx_notify) };
    let tx_buf = HostSendBuffer {
        shared: Arc::clone(&tx_shared),
        space_notify: Arc::clone(&tx_space_notify),
        ring: RingStorage::new(tx_cap),
    };
    let returned = HostTcpBuffers { rx_shared, rx_notify, tx_shared, tx_space_notify };
    (rx_buf, tx_buf, returned)
}

/// Host bindings context driving an embedded [`netstack3_core::StackState`].
#[derive(Clone)]
pub struct HostBindingsCtx {
    tx_frames: mpsc::Sender<IpFrame>,
    tx_dropped_frames: Arc<AtomicU64>,
    timer_wheel: Arc<HostTimerWheel>,
    tcp_settings: Arc<TcpSettings>,
}

impl fmt::Debug for HostBindingsCtx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostBindingsCtx")
            .field("tx_dropped_frames", &self.tx_dropped_frames.load(Ordering::Relaxed))
            .field("timer_wheel", &self.timer_wheel)
            .field("gso_enabled", &self.tcp_settings.gso_enabled)
            .finish_non_exhaustive()
    }
}

impl HostBindingsCtx {
    pub fn new(tx_frames: mpsc::Sender<IpFrame>) -> Self {
        let sizes =
            BufferSizeSettings::new(TCP_MIN_BUFFER_SIZE, TCP_BUFFER_SIZE, TCP_MAX_BUFFER_SIZE)
                .expect("valid TCP buffer sizes");
        Self {
            tx_frames,
            tx_dropped_frames: Arc::new(AtomicU64::new(0)),
            timer_wheel: Arc::new(HostTimerWheel::default()),
            tcp_settings: Arc::new(TcpSettings {
                receive_buffer: sizes,
                send_buffer: sizes,
                gro_enabled: false,
                gso_enabled: false,
            }),
        }
    }

    pub fn with_tx_dropped_frames(mut self, tx_dropped_frames: Arc<AtomicU64>) -> Self {
        self.tx_dropped_frames = tx_dropped_frames;
        self
    }

    pub fn tx_dropped_frames(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.tx_dropped_frames)
    }

    pub fn timer_wheel(&self) -> Arc<HostTimerWheel> {
        Arc::clone(&self.timer_wheel)
    }
}

impl BindingsSyncTypes for HostBindingsCtx {
    type Mutex = RawMutex;
    type RwLock = RawRwLock;
    type Once = StdOnce;
}

impl InstantBindingsTypes for HostBindingsCtx {
    type Instant = HostInstant;
    type AtomicInstant = AtomicHostInstant;
    type BootInstant = HostInstant;
}

impl InstantContext for HostBindingsCtx {
    fn now(&self) -> HostInstant {
        HostInstant::now()
    }

    fn boot_now(&self) -> HostInstant {
        HostInstant::now()
    }
}

impl TimerBindingsTypes for HostBindingsCtx {
    type Timer<T: TimerType> = HostTimer<T>;
    type DispatchId = TimerId<Self>;
    type UniqueTimerId = HostTimerId;
}

macro_rules! impl_host_timer_context {
    ($timer_type:ty) => {
        impl TimerContext<$timer_type> for HostBindingsCtx {
            fn new_timer(&mut self, id: Self::DispatchId) -> Self::Timer<$timer_type> {
                HostTimer {
                    id: self.timer_wheel.allocate_id(),
                    dispatch_id: id,
                    wheel: Arc::clone(&self.timer_wheel),
                    _marker: PhantomData,
                }
            }

            fn schedule_timer_instant(
                &mut self,
                time: HostInstant,
                timer: &mut Self::Timer<$timer_type>,
            ) -> Option<HostInstant> {
                self.timer_wheel.schedule(timer.id, timer.dispatch_id.clone(), time)
            }

            fn cancel_timer(
                &mut self,
                timer: &mut Self::Timer<$timer_type>,
            ) -> Option<HostInstant> {
                self.timer_wheel.cancel(timer.id)
            }

            fn scheduled_instant(
                &self,
                timer: &mut Self::Timer<$timer_type>,
            ) -> Option<HostInstant> {
                self.timer_wheel.scheduled_instant(timer.id)
            }

            fn unique_timer_id(&self, timer: &Self::Timer<$timer_type>) -> Self::UniqueTimerId {
                timer.id
            }
        }
    };
}

impl_host_timer_context!(MonotonicTimer);
impl_host_timer_context!(BootTimer);
impl_host_timer_context!(WakeTimer);

impl TxMetadataBindingsTypes for HostBindingsCtx {
    type TxMetadata = CoreTxMetadata<Self>;
}

impl RngContext for HostBindingsCtx {
    type Rng<'a> = HostSysRng;

    fn rng(&mut self) -> Self::Rng<'_> {
        HostSysRng
    }
}

impl MatcherBindingsTypes for HostBindingsCtx {
    type DeviceClass = ();
    type BindingsPacketMatcher = HostPacketMatcher;
}

impl SocketOpsFilterBindingContext<DeviceId<HostBindingsCtx>> for HostBindingsCtx {
    fn socket_ops_filter(&self) -> impl SocketOpsFilter<DeviceId<HostBindingsCtx>> {
        PassThroughSocketOpsFilter
    }
}

impl DeviceBufferBindingsTypes for HostBindingsCtx {
    type TxBuffer = Buf<Vec<u8>>;
    type TxAllocator = VecBufAllocator;
}

impl DeviceLayerStateTypes for HostBindingsCtx {
    type LoopbackDeviceState = HostDeviceState;
    type EthernetDeviceState = HostDeviceState;
    type BlackholeDeviceState = HostDeviceState;
    type PureIpDeviceState = HostDeviceState;
    type IpsecDeviceState = HostDeviceState;
    type DeviceIdentifier = HostDeviceId;
}

impl DeviceSocketTypes for HostBindingsCtx {
    type SocketState<D: Send + Sync + fmt::Debug> = ();
}

impl DeviceSocketBindingsContext<DeviceId<Self>> for HostBindingsCtx {
    fn receive_frame(
        &self,
        _socket_id: &SocketId<Self>,
        _device: &DeviceId<Self>,
        _frame: Frame<&[u8]>,
        _raw_frame: &[u8],
    ) -> Result<(), ReceiveFrameError> {
        Ok(())
    }
}

impl ReceiveQueueBindingsContext<LoopbackDeviceId<Self>> for HostBindingsCtx {
    fn wake_rx_task(&mut self, _device: &LoopbackDeviceId<Self>) {}
}

impl<D: Clone + Into<DeviceId<Self>>> TransmitQueueBindingsContext<D> for HostBindingsCtx {
    fn wake_tx_task(&mut self, _device: &D) {}
}

impl DeviceLayerEventDispatcher for HostBindingsCtx {
    type DequeueContext = ();

    fn send_ethernet_frame(
        &mut self,
        _device: &EthernetDeviceId<Self>,
        _frame: Buf<Vec<u8>>,
        _dequeue_context: Option<&mut Self::DequeueContext>,
        _csum_offload: Option<ChecksumOffloadResult>,
    ) -> Result<(), DeviceSendFrameError> {
        Ok(())
    }

    fn send_ip_packet(
        &mut self,
        _device: &PureIpDeviceId<Self>,
        packet: Buf<Vec<u8>>,
        ip_version: NetIpVersion,
        _dequeue_context: Option<&mut Self::DequeueContext>,
        _csum_offload: Option<ChecksumOffloadResult>,
    ) -> Result<(), DeviceSendFrameError> {
        let version = match ip_version {
            NetIpVersion::V4 => IpVersion::V4,
            NetIpVersion::V6 => IpVersion::V6,
        };
        let frame = IpFrame { version, bytes: packet.into_inner() };
        match self.tx_frames.try_send(frame) {
            Ok(()) => Ok(()),
            // Under link congestion, record the drop and let TCP RTO/window
            // control adapt rather than panicking or blocking core locks.
            Err(_) => {
                let drops = self.tx_dropped_frames.fetch_add(1, Ordering::Relaxed) + 1;
                if drops == 1 || drops % TX_DROP_WARN_SAMPLE_INTERVAL == 0 {
                    warn!("host TX frame queue full; dropped {drops} outbound frame(s)");
                }
                Ok(())
            }
        }
    }
}

impl TcpBindingsTypes for HostBindingsCtx {
    type ReceiveBuffer = HostReceiveBuffer;
    type SendBuffer = HostSendBuffer;
    type ReturnedBuffers = HostTcpBuffers;
    type ListenerNotifierOrProvidedBuffers = HostTcpSocketConfig;

    fn new_passive_open_buffers(
        buffer_sizes: BufferSizes,
    ) -> (Self::ReceiveBuffer, Self::SendBuffer, Self::ReturnedBuffers) {
        new_host_tcp_buffers(buffer_sizes)
    }
}

impl SettingsContext<TcpSettings> for HostBindingsCtx {
    fn settings(&self) -> impl std::ops::Deref<Target = TcpSettings> + '_ {
        &*self.tcp_settings
    }
}

impl TcpSocketDestructionContext for HostBindingsCtx {
    fn defer_tcp_socket_destruction<I, S>(&self, _result: RemoveResourceResultWithContext<S, Self>)
    where
        I: Ip,
        S: SocketDiagnosticsSeed<Output = TcpSocketDiagnostics<I, Self::Instant>> + Send + 'static,
    {
    }
}

impl IpRoutingBindingsTypes for HostBindingsCtx {
    type RoutingTableId = ();
}

impl MarksBindingsContext for HostBindingsCtx {
    fn marks_to_keep_on_egress() -> &'static [MarkDomain] {
        &[]
    }

    fn marks_to_set_on_ingress() -> &'static [MarkDomain] {
        &[]
    }
}

impl UdpBindingsTypes for HostBindingsCtx {
    type ExternalData<I: Ip> = UdpSocketExternalData;
    type SendToken = ();
}

impl<I: IpExt> UdpReceiveBindingsContext<I, DeviceId<Self>> for HostBindingsCtx {
    fn receive_udp(
        &mut self,
        id: &UdpSocketId<I, WeakDeviceId<Self>, Self>,
        _device_id: &DeviceId<Self>,
        meta: UdpPacketMeta<I>,
        body: &[u8],
    ) -> Result<(), ReceiveUdpError> {
        let UdpSocketExternalData::Receiver(tx) = id.external_data() else {
            return Ok(());
        };
        let src_port = meta.src_port.map_or(0, NonZeroU16::get);
        let datagram = ReceivedUdpDatagram {
            src: SocketAddr::new(meta.src_ip.to_ip_addr().into(), src_port),
            orig_dst: SocketAddr::new(meta.dst_ip.to_ip_addr().into(), meta.dst_port.get()),
            payload: body.to_vec(),
        };
        match tx.try_send(datagram) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => Err(ReceiveUdpError::QueueFull),
        }
    }

    fn on_socket_error(
        &mut self,
        _id: &UdpSocketId<I, WeakDeviceId<Self>, Self>,
        _err: PendingDatagramSocketError,
    ) {
    }
}

impl IcmpEchoBindingsTypes for HostBindingsCtx {
    type ExternalData<I: Ip> = IcmpEchoExternalData;
    type SendToken = ();
}

impl<I: IpExt> IcmpEchoBindingsContext<I, DeviceId<Self>> for HostBindingsCtx {
    fn receive_icmp_echo_reply<B: BufferMut>(
        &mut self,
        conn: &IcmpSocketId<I, WeakDeviceId<Self>, Self>,
        _device: &DeviceId<Self>,
        src_ip: I::Addr,
        dst_ip: I::Addr,
        id: u16,
        data: B,
    ) -> Result<(), ReceiveIcmpEchoError> {
        let Some(tx) = &conn.external_data().reply_tx else {
            return Ok(());
        };
        let reply = ReceivedIcmpEchoReply {
            src_ip: src_ip.to_ip_addr().into(),
            dst_ip: dst_ip.to_ip_addr().into(),
            id,
            payload: data.as_ref().to_vec(),
        };
        match tx.try_send(reply) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => Err(ReceiveIcmpEchoError::QueueFull),
        }
    }
}

impl RawIpSocketsBindingsTypes for HostBindingsCtx {
    type RawIpSocketState<I: Ip> = ();
}

impl<I: IpExt> RawIpSocketsBindingsContext<I, DeviceId<Self>> for HostBindingsCtx {
    fn receive_packet<B: SplitByteSlice>(
        &self,
        _socket: &RawIpSocketId<I, WeakDeviceId<Self>, Self>,
        _packet: &I::Packet<B>,
        _device: &DeviceId<Self>,
    ) -> Result<(), ReceivePacketError> {
        Ok(())
    }
}

impl ReferenceNotifiers for HostBindingsCtx {
    type ReferenceReceiver<T: 'static> = HostReferenceReceiver<T>;
    type ReferenceNotifier<T: Send + 'static> = HostReferenceNotifier<T>;

    fn new_reference_notifier<T: Send + 'static>(
        _debug_references: DynDebugReferences,
    ) -> (Self::ReferenceNotifier<T>, Self::ReferenceReceiver<T>) {
        let (tx, rx) = oneshot::channel();
        (HostReferenceNotifier(Some(tx)), HostReferenceReceiver { receiver: rx })
    }
}

impl DeferredResourceRemovalContext for HostBindingsCtx {
    fn defer_removal<T: Send + 'static>(&mut self, _receiver: Self::ReferenceReceiver<T>) {}
}

impl LinkResolutionContext<EthernetLinkDevice> for HostBindingsCtx {
    type Notifier = NoopLinkResolutionNotifier;
}

impl<I: Ip> EventContext<IpDeviceEvent<DeviceId<Self>, I, HostInstant>> for HostBindingsCtx {
    fn on_event(&mut self, _event: IpDeviceEvent<DeviceId<Self>, I, HostInstant>) {}
}

impl<I: IpExt> EventContext<IpLayerEvent<DeviceId<Self>, I>> for HostBindingsCtx {
    fn on_event(&mut self, _event: IpLayerEvent<DeviceId<Self>, I>) {}
}

impl<I: Ip>
    EventContext<neighbor::Event<net_types::ethernet::Mac, EthernetDeviceId<Self>, I, HostInstant>>
    for HostBindingsCtx
{
    fn on_event(
        &mut self,
        _event: neighbor::Event<net_types::ethernet::Mac, EthernetDeviceId<Self>, I, HostInstant>,
    ) {
    }
}

impl EventContext<RouterAdvertisementEvent<DeviceId<Self>>> for HostBindingsCtx {
    fn on_event(&mut self, _event: RouterAdvertisementEvent<DeviceId<Self>>) {}
}

impl EventContext<EthernetDeviceEvent<EthernetDeviceId<Self>>> for HostBindingsCtx {
    fn on_event(&mut self, _event: EthernetDeviceEvent<EthernetDeviceId<Self>>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TIMEOUT: Duration = Duration::from_secs(2);

    #[fuchsia::test]
    fn ring_storage_handles_circular_wrap_around_and_peek() {
        let mut ring = RingStorage::new(8);
        assert_eq!(ring.push_slice(b"abcdef"), 6);
        assert_eq!(ring.len(), 6);
        assert_eq!(ring.available(), 2);

        let mut out = [0u8; 4];
        assert_eq!(ring.read_into(&mut out), 4);
        assert_eq!(&out, b"abcd");
        assert_eq!(ring.len(), 2);

        // Push across the circular wrap boundary.
        assert_eq!(ring.push_slice(b"123456"), 6);
        assert_eq!(ring.len(), 8);
        assert_eq!(ring.available(), 0);

        let [first, second] = ring.peek_slices(0);
        let mut combined = Vec::new();
        combined.extend_from_slice(first);
        combined.extend_from_slice(second);
        assert_eq!(&combined, b"ef123456");

        let [off_first, off_second] = ring.peek_slices(3);
        let mut off_combined = Vec::new();
        off_combined.extend_from_slice(off_first);
        off_combined.extend_from_slice(off_second);
        assert_eq!(&off_combined, b"23456");

        ring.mark_read(5);
        assert_eq!(ring.len(), 3);
        // Out-of-order write_at across wrap boundary.
        assert_eq!(ring.write_at(1, &b"XY".as_slice()), 2);
        assert_eq!(ring.write_at(0, &b"Z".as_slice()), 1);
        ring.make_readable(3);

        let mut final_out = [0u8; 6];
        assert_eq!(ring.read_into(&mut final_out), 6);
        assert_eq!(&final_out, b"456ZXY");
    }

    #[fuchsia::test]
    fn host_timer_wheel_schedules_reschedules_cancels_and_pops_deterministically() {
        let wheel = HostTimerWheel::<&'static str>::default();
        let t1 = wheel.allocate_id();
        let t2 = wheel.allocate_id();
        let t3 = wheel.allocate_id();

        assert_eq!(wheel.schedule(t1, "first", HostInstant(100)), None);
        assert_eq!(wheel.schedule(t2, "second", HostInstant(50)), None);
        assert_eq!(wheel.schedule(t3, "third", HostInstant(200)), None);
        assert_eq!(wheel.scheduled_instant(t2), Some(HostInstant(50)));

        // Reschedule t1 earlier than t2.
        assert_eq!(wheel.schedule(t1, "first", HostInstant(25)), Some(HostInstant(100)));
        // Cancel t2.
        assert_eq!(wheel.cancel(t2), Some(HostInstant(50)));
        assert_eq!(wheel.cancel(t2), None);
        assert_eq!(wheel.scheduled_instant(t2), None);

        // Before earliest deadline: nothing pops, next deadline is 25.
        let (expired, next) = wheel.pop_expired(HostInstant(24));
        assert!(expired.is_empty());
        assert_eq!(next, Some(HostInstant(25)));

        // At t=25: t1 pops, next deadline is t3 at 200.
        let (expired, next) = wheel.pop_expired(HostInstant(25));
        assert_eq!(expired, vec![("first", t1)]);
        assert_eq!(next, Some(HostInstant(200)));

        // Clear removes remaining timers.
        wheel.clear();
        let (expired, next) = wheel.pop_expired(HostInstant(u64::MAX));
        assert!(expired.is_empty());
        assert_eq!(next, None);
    }

    #[fuchsia::test]
    async fn host_tcp_buffers_handles_empty_read_backpressure_eof_and_close_tx() {
        let (mut rx_buf, mut tx_buf, buffers) =
            new_host_tcp_buffers(BufferSizes { receive: 8, send: 8 });
        // Shrink test capacity explicitly for deterministic backpressure testing.
        {
            let mut rx_state = buffers.rx_shared.lock();
            rx_state.ring = RingStorage::new(8);
            let mut tx_state = buffers.tx_shared.lock();
            tx_state.capacity = 8;
            tx_buf.ring = RingStorage::new(8);
        }

        // Empty read slice must return 0 immediately without blocking even when !eof.
        let n = tokio::time::timeout(TEST_TIMEOUT, buffers.read_from_guest(&mut [])).await.unwrap();
        assert_eq!(n, 0);

        // Receiving data wakes read_from_guest, and dropping rx_buf signals EOF.
        assert_eq!(rx_buf.write_at(0, &b"hello".as_slice()), 5);
        rx_buf.make_readable(5, false);
        let mut read_out = [0u8; 8];
        let n = tokio::time::timeout(TEST_TIMEOUT, buffers.read_from_guest(&mut read_out))
            .await
            .unwrap();
        assert_eq!(&read_out[..n], b"hello");

        drop(rx_buf);
        let eof = tokio::time::timeout(TEST_TIMEOUT, buffers.read_from_guest(&mut read_out))
            .await
            .unwrap();
        assert_eq!(eof, 0);

        // Fill TX capacity completely and verify backpressure wakes on mark_read.
        let written = buffers.write_to_guest(b"12345678").await.unwrap();
        assert_eq!(written, 8);
        assert_eq!(tx_buf.limits().len, 8);

        let blocked_buffers = buffers.clone();
        let blocked_writer =
            tokio::spawn(async move { blocked_buffers.write_to_guest(b"AB").await });
        tokio::task::yield_now().await;
        assert!(!blocked_writer.is_finished());

        // mark_read pulls pending bytes before advancing without panicking.
        tx_buf.mark_read(4);
        let resumed = tokio::time::timeout(TEST_TIMEOUT, blocked_writer).await.unwrap().unwrap();
        assert_eq!(resumed, Some(2));

        // close_tx rejects post-FIN writes immediately and wakes blocked writers.
        assert_eq!(buffers.write_to_guest(b"CD").await, Some(2));
        let post_fin_buffers = buffers.clone();
        let post_fin_writer =
            tokio::spawn(async move { post_fin_buffers.write_to_guest(b"EF").await });
        tokio::task::yield_now().await;
        buffers.close_tx();
        let post_fin_res =
            tokio::time::timeout(TEST_TIMEOUT, post_fin_writer).await.unwrap().unwrap();
        assert_eq!(post_fin_res, None);
        assert_eq!(buffers.write_to_guest(b"Z").await, None);
    }

    #[fuchsia::test]
    fn host_packet_matcher_rate_limits_warning_cadence() {
        assert!(HostPacketMatcher::should_log_warn(1));
        assert!(HostPacketMatcher::should_log_warn(BLOCKED_WARN_INITIAL_BURST));
        assert!(!HostPacketMatcher::should_log_warn(BLOCKED_WARN_INITIAL_BURST + 1));
        assert!(HostPacketMatcher::should_log_warn(BLOCKED_WARN_SAMPLE_INTERVAL));
        assert!(!HostPacketMatcher::should_log_warn(BLOCKED_WARN_SAMPLE_INTERVAL + 1));
    }

    #[fuchsia::test]
    fn send_ip_packet_counts_tx_drops_when_channel_is_full() {
        use net_types::ip::Mtu;
        use netstack3_core::device::{PureIpDevice, PureIpDeviceCreationProperties};
        use netstack3_core::ip::IidSecret;
        use netstack3_core::routes::RawMetric;
        use netstack3_core::{ChecksumOffloadSpec, StackStateBuilder};

        let (tx_frames, mut rx_frames) = mpsc::channel(1);
        let drops = Arc::new(AtomicU64::new(0));
        let mut bindings_ctx =
            HostBindingsCtx::new(tx_frames).with_tx_dropped_frames(Arc::clone(&drops));
        let mut builder = StackStateBuilder::default();
        let _ = builder
            .ipv6_builder()
            .slaac_stable_secret_key(IidSecret::new_random(&mut bindings_ctx.rng()));
        let core_ctx = builder.build_with_ctx(&mut bindings_ctx);

        let pure_ip_id = core_ctx.api(&mut bindings_ctx).device::<PureIpDevice>().add_device(
            HostDeviceId { id: NonZeroU64::new(1).unwrap(), name: "test-pure-ip".to_string() },
            PureIpDeviceCreationProperties {
                max_mtu: Mtu::new(1500),
                tx_offload_spec: ChecksumOffloadSpec::none(),
            },
            RawMetric(100),
            HostDeviceState,
            VecBufAllocator,
        );

        // First packet fills the 1-slot channel.
        bindings_ctx
            .send_ip_packet(
                &pure_ip_id,
                Buf::new(vec![0x45, 1, 2, 3], ..),
                NetIpVersion::V4,
                None,
                None,
            )
            .unwrap();
        assert_eq!(drops.load(Ordering::Relaxed), 0);

        // Second packet hits channel backpressure and increments the drop counter.
        bindings_ctx
            .send_ip_packet(
                &pure_ip_id,
                Buf::new(vec![0x45, 4, 5, 6], ..),
                NetIpVersion::V4,
                None,
                None,
            )
            .unwrap();
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(bindings_ctx.tx_dropped_frames().load(Ordering::Relaxed), 1);

        // Draining the channel allows subsequent packets through cleanly.
        let delivered = rx_frames.try_recv().expect("first packet delivered");
        assert_eq!(delivered, IpFrame { version: IpVersion::V4, bytes: vec![0x45, 1, 2, 3] });
        bindings_ctx
            .send_ip_packet(
                &pure_ip_id,
                Buf::new(vec![0x60, 7, 8, 9], ..),
                NetIpVersion::V6,
                None,
                None,
            )
            .unwrap();
        assert_eq!(drops.load(Ordering::Relaxed), 1);

        let _ = core_ctx.api(&mut bindings_ctx).device::<PureIpDevice>().remove_device(pure_ip_id);
        bindings_ctx.timer_wheel().clear();
    }

    #[fuchsia::test]
    fn host_bindings_ctx_initializes_tcp_settings_with_offloads_disabled() {
        let (tx_frames, _rx_frames) = mpsc::channel(1);
        let bindings_ctx = HostBindingsCtx::new(tx_frames);
        let settings = SettingsContext::<TcpSettings>::settings(&bindings_ctx);
        assert!(!settings.gro_enabled);
        assert!(!settings.gso_enabled);
    }
}
