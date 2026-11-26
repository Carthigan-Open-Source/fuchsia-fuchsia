// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `MemoryAllocator` and `MemoryAllocatorOwner` traits plus the built-in System RAM allocators.

use crate::metrics::SysmemMetrics;
use crate::protected_ranges::ProtectedRangesCoreControl;
use crate::snapshot_annotation::SnapshotAnnotationRegister;
use fidl_fuchsia_hardware_sysmem as fhw_sysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_inspect as inspect;
use std::cell::RefCell;
use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::rc::Weak;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ALLOCATOR_ID: AtomicU64 = AtomicU64::new(0);

/// Generates a process-unique allocator ID.
pub fn next_allocator_id() -> u64 {
    NEXT_ALLOCATOR_ID.fetch_add(1, Ordering::Relaxed)
}

/// Borrowed lookup trait for [`HeapKey`], enabling zero-allocation lookups in
/// `HashMap<HeapKey, V>` and `BTreeMap<HeapKey, V>` using `&("heap_type", id) as &dyn HeapKeyLookup`.
pub trait HeapKeyLookup {
    fn heap_type(&self) -> &str;
    fn id(&self) -> u64;
}

impl HeapKeyLookup for (&str, u64) {
    fn heap_type(&self) -> &str {
        self.0
    }

    fn id(&self) -> u64 {
        self.1
    }
}

impl PartialEq for dyn HeapKeyLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        (self.heap_type(), self.id()) == (other.heap_type(), other.id())
    }
}

impl Eq for dyn HeapKeyLookup + '_ {}

impl PartialOrd for dyn HeapKeyLookup + '_ {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for dyn HeapKeyLookup + '_ {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        (self.heap_type(), self.id()).cmp(&(other.heap_type(), other.id()))
    }
}

impl Hash for dyn HeapKeyLookup + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.heap_type(), self.id()).hash(state);
    }
}

/// Hashable/orderable map key for [`fsysmem2::Heap`] (`heap_type`, `id`).
///
/// Stores the canonical [`fsysmem2::Heap`] so callers such as `foreach_secure_heap` can borrow
/// `&fsysmem2::Heap` directly without per-call `String` allocations.
#[derive(Clone, Debug)]
pub struct HeapKey {
    heap: fsysmem2::Heap,
}

impl HeapKeyLookup for HeapKey {
    fn heap_type(&self) -> &str {
        self.heap_type()
    }

    fn id(&self) -> u64 {
        self.id()
    }
}

impl PartialEq for HeapKey {
    fn eq(&self, other: &Self) -> bool {
        (self.heap_type(), self.id()) == (other.heap_type(), other.id())
    }
}

impl Eq for HeapKey {}

impl PartialOrd for HeapKey {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapKey {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        (self.heap_type(), self.id()).cmp(&(other.heap_type(), other.id()))
    }
}

impl Hash for HeapKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.heap_type(), self.id()).hash(state);
    }
}

impl<'a> std::borrow::Borrow<dyn HeapKeyLookup + 'a> for HeapKey {
    fn borrow(&self) -> &(dyn HeapKeyLookup + 'a) {
        self
    }
}

impl HeapKey {
    /// Constructs a `HeapKey` from `(heap_type, id)`.
    pub fn new(heap_type: impl Into<String>, id: u64) -> Self {
        Self { heap: sysmem_version::make_heap(heap_type.into(), id) }
    }

    /// Converts a [`fsysmem2::Heap`] into a `HeapKey` if both fields are present.
    pub fn try_from_heap(heap: &fsysmem2::Heap) -> Option<Self> {
        Some(Self { heap: sysmem_version::make_heap(heap.heap_type.clone()?, heap.id?) })
    }

    /// Returns the heap type string.
    pub fn heap_type(&self) -> &str {
        self.heap.heap_type.as_deref().expect("HeapKey always stores heap_type")
    }

    /// Returns the heap ID.
    pub fn id(&self) -> u64 {
        self.heap.id.expect("HeapKey always stores id")
    }

    /// Borrows the canonical FIDL [`fsysmem2::Heap`] without allocating.
    pub fn as_heap(&self) -> &fsysmem2::Heap {
        &self.heap
    }

    /// Clones the canonical FIDL [`fsysmem2::Heap`].
    pub fn to_heap(&self) -> fsysmem2::Heap {
        self.heap.clone()
    }

    /// Zero-allocation lookup in a `HashMap<HeapKey, V>` by `(heap_type, id)`.
    pub fn get_from_hash<'a, V>(
        map: &'a HashMap<HeapKey, V>,
        heap_type: &str,
        id: u64,
    ) -> Option<&'a V> {
        map.get(&(heap_type, id) as &dyn HeapKeyLookup)
    }

    /// Zero-allocation mutable lookup in a `HashMap<HeapKey, V>` by `(heap_type, id)`.
    pub fn get_mut_from_hash<'a, V>(
        map: &'a mut HashMap<HeapKey, V>,
        heap_type: &str,
        id: u64,
    ) -> Option<&'a mut V> {
        map.get_mut(&(heap_type, id) as &dyn HeapKeyLookup)
    }

    /// Zero-allocation lookup in a `HashMap<HeapKey, V>` from a [`fsysmem2::Heap`].
    pub fn get_heap_from_hash<'a, V>(
        map: &'a HashMap<HeapKey, V>,
        heap: &fsysmem2::Heap,
    ) -> Option<&'a V> {
        Self::get_from_hash(map, heap.heap_type.as_deref()?, heap.id?)
    }

    /// Zero-allocation mutable lookup in a `HashMap<HeapKey, V>` from a [`fsysmem2::Heap`].
    pub fn get_heap_mut_from_hash<'a, V>(
        map: &'a mut HashMap<HeapKey, V>,
        heap: &fsysmem2::Heap,
    ) -> Option<&'a mut V> {
        Self::get_mut_from_hash(map, heap.heap_type.as_deref()?, heap.id?)
    }

    /// Zero-allocation membership check in a `HashMap<HeapKey, V>` by `(heap_type, id)`.
    #[cfg(test)]
    pub fn contains_in_hash<V>(map: &HashMap<HeapKey, V>, heap_type: &str, id: u64) -> bool {
        map.contains_key(&(heap_type, id) as &dyn HeapKeyLookup)
    }

    /// Zero-allocation removal from a `HashMap<HeapKey, V>` by `(heap_type, id)`.
    #[cfg(test)]
    pub fn remove_from_hash<V>(
        map: &mut HashMap<HeapKey, V>,
        heap_type: &str,
        id: u64,
    ) -> Option<V> {
        map.remove(&(heap_type, id) as &dyn HeapKeyLookup)
    }

    /// Zero-allocation membership check in a `HashMap<HeapKey, V>` from a [`fsysmem2::Heap`].
    #[cfg(test)]
    pub fn contains_heap_in_hash<V>(map: &HashMap<HeapKey, V>, heap: &fsysmem2::Heap) -> bool {
        let (Some(heap_type), Some(id)) = (heap.heap_type.as_deref(), heap.id) else {
            return false;
        };
        Self::contains_in_hash(map, heap_type, id)
    }

    /// Zero-allocation removal from a `HashMap<HeapKey, V>` by [`fsysmem2::Heap`].
    #[cfg(test)]
    pub fn remove_heap_from_hash<V>(
        map: &mut HashMap<HeapKey, V>,
        heap: &fsysmem2::Heap,
    ) -> Option<V> {
        Self::remove_from_hash(map, heap.heap_type.as_deref()?, heap.id?)
    }

    /// Zero-allocation lookup in a `BTreeMap<HeapKey, V>` by `(heap_type, id)`.
    #[cfg(test)]
    pub fn get_from_btree<'a, V>(
        map: &'a BTreeMap<HeapKey, V>,
        heap_type: &str,
        id: u64,
    ) -> Option<&'a V> {
        map.get(&(heap_type, id) as &dyn HeapKeyLookup)
    }

    /// Zero-allocation lookup in a `BTreeMap<HeapKey, V>` from a [`fsysmem2::Heap`].
    #[cfg(test)]
    pub fn get_heap_from_btree<'a, V>(
        map: &'a BTreeMap<HeapKey, V>,
        heap: &fsysmem2::Heap,
    ) -> Option<&'a V> {
        Self::get_from_btree(map, heap.heap_type.as_deref()?, heap.id?)
    }
}

/// Interface passed to `MemoryAllocator` implementations to access `Sysmem`-owned resources (BTI,
/// Inspect root, metrics, feedback annotations, secure-mem range control), enabling fakes in unit
/// tests where no real hardware BTI or SecureMem driver is available.
///
/// # `RefCell` non-reentrancy invariant
///
/// Methods such as `check_for_unbind()`, `on_allocation_failure()`,
/// `protected_ranges_core_control()`, `snapshot_annotation_register()`, and `metrics()` are called
/// while the calling `MemoryAllocator` (typically held inside `Rc<RefCell<...>>`) is mutably
/// borrowed. Owner implementations must not synchronously re-borrow that allocator during these
/// callbacks.
pub trait MemoryAllocatorOwner {
    /// Parent Inspect node under which allocators create their child nodes.
    fn heap_node(&self) -> &inspect::Node;

    /// BTI used to create contiguous VMOs and pin protected ranges, or `None` when no BTI is
    /// available in this environment.
    fn bti(&self) -> Option<&zx::Bti>;

    /// Creates a physical VMO covering `[base, base + size)` (for VDEC / TEE-managed physical
    /// ranges).
    fn create_physical_vmo(&self, base: u64, size: u64) -> Result<zx::Vmo, zx::Status>;

    /// Called after every delete that leaves an allocator empty.
    fn check_for_unbind(&mut self) {}

    /// Optional Feedback snapshot annotation register for reporting DMA corruptions.
    fn snapshot_annotation_register(&mut self) -> Option<&mut SnapshotAnnotationRegister>;

    /// Sysmem Cobalt metrics recorder.
    fn metrics(&mut self) -> &mut SysmemMetrics;

    /// Returns the lower-layer HW protection range controller for `heap`.
    fn protected_ranges_core_control(
        &mut self,
        _heap: &fsysmem2::Heap,
    ) -> &mut dyn ProtectedRangesCoreControl {
        // Avoid requiring unrelated tests to implement.
        panic!("protected_ranges_core_control() not implemented by owner");
    }

    /// Whether dynamic HW protection range management is disabled via structured config.
    fn protected_ranges_disable_dynamic(&self) -> bool {
        false
    }

    /// Called when a bounded pool fails an allocation due to space exhaustion, triggering
    /// diagnostic collection summary logging.
    fn on_allocation_failure(&mut self) {}
}

/// Registry of destroy callbacks keyed by `u64`, invoking all remaining registered callbacks on
/// drop.
#[derive(Default)]
pub struct DestroyCallbacks {
    callbacks: BTreeMap<u64, Box<dyn FnOnce()>>,
}

impl DestroyCallbacks {
    pub fn add(&mut self, key: u64, callback: Box<dyn FnOnce()>) {
        let prev = self.callbacks.insert(key, callback);
        debug_assert!(prev.is_none());
    }

    pub fn remove(&mut self, key: u64) {
        // The key isn't required to be in the map in case of failures during create.
        self.callbacks.remove(&key);
    }
}

impl Drop for DestroyCallbacks {
    fn drop(&mut self) {
        let callbacks = std::mem::take(&mut self.callbacks);
        for (_, cb) in callbacks {
            cb();
        }
    }
}

/// Abstraction over sysmem memory heaps (System RAM, Contiguous System RAM, Contiguous/Protected
/// pools, and External FIDL `fuchsia.hardware.sysmem.Heap` allocators).
pub trait MemoryAllocator {
    /// Allocates a parent VMO backing a single buffer.
    ///
    /// * `raw_vmo_size`: needed size in bytes, rounded up to a page boundary.
    /// * `min_physical_alignment`: optional minimum alignment of the physical base address; an
    ///   allocator that doesn't allocate physically contiguous memory may ignore it or return
    ///   `Err(zx::Status::NOT_SUPPORTED)`.
    /// * `settings`: allocators may observe `settings` if needed, but are discouraged from looking
    ///   at `settings` unless really needed; `settings.buffer_settings.size_bytes` is the logical
    ///   size in bytes not rounded up to a page boundary, so most allocators only care about
    ///   `raw_vmo_size`.
    /// * `name`: optional debug name.
    /// * `buffer_collection_id` + `buffer_index`: retrievable from a sysmem-provided VMO using
    ///   `GetVmoInfo`. Because the sysmem-provided VMO may be a child (or grandchild) of
    ///   `parent_vmo`, the koid of `parent_vmo` is not generally retrievable from a
    ///   sysmem-provided VMO derived from `parent_vmo`. Allocators that do not need to correlate a
    ///   sysmem-provided VMO to a `parent_vmo` can ignore `buffer_collection_id` and
    ///   `buffer_index`.
    ///
    /// Errors may be logged for debugging, while errors reported to sysmem clients are sanitized
    /// to `Error::NoMemory` / `ZX_ERR_NO_MEMORY`.
    fn allocate(
        &mut self,
        raw_vmo_size: u64,
        min_physical_alignment: Option<u64>,
        settings: &fsysmem2::SingleBufferSettings,
        name: Option<&str>,
        buffer_collection_id: u64,
        buffer_index: u32,
    ) -> Result<zx::Vmo, zx::Status>;

    /// Takes ownership of `parent_vmo` (once `ZX_VMO_ZERO_CHILDREN` has fired) and closes it so
    /// its backing memory can be freed/reclaimed/recycled.
    ///
    /// This should also clean up any tracking of the `(buffer_collection_id, buffer_index)`
    /// combination: zero sysmem-provided VMOs exist at this point, so it is impossible for any
    /// sysmem-provided VMO to show up again with `parent_vmo`'s `(buffer_collection_id,
    /// buffer_index)`.
    fn delete(&mut self, parent_vmo: zx::Vmo);

    /// Returns `(phys_base, size)` for physical/contiguous pools, or `Err(zx::Status::NOT_SUPPORTED)`.
    fn get_physical_memory_info(&self) -> Result<(u64, u64), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    /// Returns the heap's advertised [`fhw_sysmem::HeapProperties`].
    fn heap_properties(&self) -> &fhw_sysmem::HeapProperties;

    /// Marks a secure allocator ready once the TEE has instructed hardware to make the physical
    /// range secure/protected. Together with [`clear_ready`](Self::clear_ready) and
    /// [`is_ready`](Self::is_ready), this prevents using a sysmem-configured secure heap before
    /// hardware protection is in place.
    ///
    /// Default implementation panics (only called on secure allocators).
    fn set_ready(&mut self) {
        panic!("set_ready() not implemented for this MemoryAllocator");
    }

    /// Clears ready state when SecureMem disconnects so no further allocations are served from an
    /// unprotected secure heap.
    ///
    /// # Safety
    ///
    /// Callers must only invoke `clear_ready()` on a clean SecureMem disconnect after hardware
    /// protection ranges have already been torn down, because implementations such as
    /// `ContiguousPooledMemoryAllocator::clear_ready` unpin all tracked protected-range PMTs
    /// (`unsafe { pmt.unpin() }`).
    ///
    /// Default implementation panics (only called on secure allocators).
    unsafe fn clear_ready(&mut self) {
        panic!("clear_ready() not implemented for this MemoryAllocator");
    }

    /// Safely prepares the allocator for full in-process server shutdown when hardware protection
    /// teardown cannot be assumed (for example, `Sysmem::shutdown` during unit tests).
    ///
    /// Unlike [`clear_ready`](Self::clear_ready), implementations must NOT call `unsafe {
    /// pmt.unpin() }` on potentially active protected ranges; instead they drop `zx::Pmt` handles
    /// directly so Zircon quarantines any pinned physical pages safely.
    fn on_server_shutdown(&mut self) {}

    /// Returns `true` if the allocator is ready to serve allocations (preventing use of a
    /// sysmem-configured secure heap before the TEE has configured hardware protection).
    ///
    /// Default implementation returns `true`.
    fn is_ready(&self) -> bool {
        true
    }

    /// Registers a callback invoked when this allocator is dropped.
    fn add_destroy_callback(&mut self, key: u64, callback: Box<dyn FnOnce()>);

    /// Unregisters a previously registered destroy callback if present.
    fn remove_destroy_callback(&mut self, key: u64);

    /// Returns `true` if there are no outstanding allocations (or if allocated VMOs independently
    /// own their pages). Allocators should normally be empty on drop, but may be non-empty during
    /// heap disconnect, restart, or shutdown (implementations should log a warning rather than
    /// panicking).
    fn is_empty(&self) -> bool;

    /// Returns the process-unique allocator ID.
    fn id(&self) -> u64;

    /// Returns `true` if newly allocated VMOs are already cleared (zeroed) by the allocator itself.
    ///
    /// Returning `true` skips both `ZX_VMO_OP_ZERO` and the `need_clear`-implied
    /// `ZX_VMO_OP_CACHE_CLEAN` in `LogicalBufferCollection::create_logical_buffer()`. Pre-zeroed
    /// allocators that still require an REE cache clean must set `heap_properties().need_flush =
    /// Some(true)`.
    fn is_already_cleared_on_allocate(&self) -> bool {
        false
    }
}

/// Helper to build a [`fhw_sysmem::HeapProperties`] table with coherency domain support.
pub fn build_heap_properties_with_coherency_domain_support(
    cpu_supported: bool,
    ram_supported: bool,
    inaccessible_supported: bool,
    need_clear: bool,
    need_flush: bool,
) -> fhw_sysmem::HeapProperties {
    fhw_sysmem::HeapProperties {
        coherency_domain_support: Some(fhw_sysmem::CoherencyDomainSupport {
            cpu_supported: Some(cpu_supported),
            ram_supported: Some(ram_supported),
            inaccessible_supported: Some(inaccessible_supported),
            ..Default::default()
        }),
        need_clear: Some(need_clear),
        need_flush: Some(need_flush),
        ..Default::default()
    }
}

/// Allocates standard non-contiguous paged System RAM VMOs via `zx::Vmo::create`.
pub struct SystemRamMemoryAllocator {
    id: u64,
    heap_properties: fhw_sysmem::HeapProperties,
    destroy_callbacks: DestroyCallbacks,
    _node: inspect::Node,
}

impl SystemRamMemoryAllocator {
    pub fn new(owner: &dyn MemoryAllocatorOwner) -> Self {
        let id = next_allocator_id();
        // Zircon guarantees created VMOs are filled with 0; sysmem doesn't need to clear it once
        // again. There's little point in flushing a demand-backed VMO that's only virtually filled
        // with 0.
        let heap_properties = build_heap_properties_with_coherency_domain_support(
            /*cpu_supported=*/ true, /*ram_supported=*/ true,
            /*inaccessible_supported=*/ true, /*need_clear=*/ false,
            /*need_flush=*/ false,
        );
        // Keep the historical Inspect node name ("SysmemRamMemoryAllocator", intentional
        // "SysmemRam" spelling) for Inspect-selector compatibility.
        let node = owner.heap_node().create_child("SysmemRamMemoryAllocator");
        node.record_uint("id", id);
        Self { id, heap_properties, destroy_callbacks: DestroyCallbacks::default(), _node: node }
    }
}

impl MemoryAllocator for SystemRamMemoryAllocator {
    fn allocate(
        &mut self,
        raw_vmo_size: u64,
        min_physical_alignment: Option<u64>,
        settings: &fsysmem2::SingleBufferSettings,
        _name: Option<&str>,
        _buffer_collection_id: u64,
        _buffer_index: u32,
    ) -> Result<zx::Vmo, zx::Status> {
        let page_size = u64::from(zx::system_get_page_size());
        debug_assert_eq!(raw_vmo_size % page_size, 0, "raw_vmo_size: {raw_vmo_size:#x}");
        debug_assert_eq!(
            settings.buffer_settings.as_ref().and_then(|s| s.raw_vmo_size),
            Some(raw_vmo_size)
        );
        if min_physical_alignment.is_some() {
            // SystemRamMemoryAllocator can't allocate physically-contiguous.
            log::error!("min_physical_alignment.is_some() unexpected");
            return Err(zx::Status::NOT_SUPPORTED);
        }
        let parent_vmo = zx::Vmo::create(raw_vmo_size)?;
        let _ = parent_vmo.set_name(&zx::Name::new_lossy("Sysmem-core"));
        Ok(parent_vmo)
    }

    fn delete(&mut self, _parent_vmo: zx::Vmo) {
        // Drop `parent_vmo`.
    }

    fn heap_properties(&self) -> &fhw_sysmem::HeapProperties {
        &self.heap_properties
    }

    fn add_destroy_callback(&mut self, key: u64, callback: Box<dyn FnOnce()>) {
        self.destroy_callbacks.add(key, callback);
    }

    fn remove_destroy_callback(&mut self, key: u64) {
        self.destroy_callbacks.remove(key);
    }

    // Since this allocator only allocates independent VMOs, it's fine to orphan those VMOs from the
    // allocator since the VMOs independently track what pages they're using.
    fn is_empty(&self) -> bool {
        true
    }

    fn id(&self) -> u64 {
        self.id
    }
}

/// Fallback allocator creating physically contiguous VMOs directly from Zircon via
/// `zx::Vmo::create_contiguous` when no contiguous pool is configured.
pub struct ContiguousSystemRamMemoryAllocator {
    id: u64,
    heap_properties: fhw_sysmem::HeapProperties,
    owner: Weak<RefCell<dyn MemoryAllocatorOwner>>,
    destroy_callbacks: DestroyCallbacks,
    _node: inspect::Node,
}

impl ContiguousSystemRamMemoryAllocator {
    pub fn new(owner: Weak<RefCell<dyn MemoryAllocatorOwner>>) -> Self {
        let id = next_allocator_id();
        // Zircon guarantees contiguous VMOs created are filled with 0; sysmem doesn't need to
        // clear it once again. Unlike non-contiguous VMOs which haven't backed pages yet,
        // contiguous VMOs have backed pages, and it's effective to flush the zeroes to RAM. Some
        // current sysmem clients rely on contiguous allocations having their initial zero-fill
        // already flushed to RAM (at least for the RAM coherency domain, this should probably
        // remain true).
        let heap_properties = build_heap_properties_with_coherency_domain_support(
            /*cpu_supported=*/ true, /*ram_supported=*/ true,
            /*inaccessible_supported=*/ true, /*need_clear=*/ false,
            /*need_flush=*/ true,
        );
        let node = {
            let owner_rc = owner
                .upgrade()
                .expect("MemoryAllocatorOwner must be live during allocator creation");
            let owner_ref = owner_rc.borrow();
            let node = owner_ref.heap_node().create_child("ContiguousSystemRamMemoryAllocator");
            node.record_uint("id", id);
            node
        };
        Self {
            id,
            heap_properties,
            owner,
            destroy_callbacks: DestroyCallbacks::default(),
            _node: node,
        }
    }
}

impl MemoryAllocator for ContiguousSystemRamMemoryAllocator {
    fn allocate(
        &mut self,
        raw_vmo_size: u64,
        min_physical_alignment: Option<u64>,
        settings: &fsysmem2::SingleBufferSettings,
        _name: Option<&str>,
        _buffer_collection_id: u64,
        _buffer_index: u32,
    ) -> Result<zx::Vmo, zx::Status> {
        let page_size = u64::from(zx::system_get_page_size());
        debug_assert_eq!(raw_vmo_size % page_size, 0, "raw_vmo_size: {raw_vmo_size:#x}");
        debug_assert_eq!(
            settings.buffer_settings.as_ref().and_then(|s| s.raw_vmo_size),
            Some(raw_vmo_size)
        );
        let alignment_log2 = match min_physical_alignment {
            Some(align) if align != 0 => align.trailing_zeros(),
            _ => 0,
        };
        let size_usize = usize::try_from(raw_vmo_size).map_err(|_| zx::Status::NO_MEMORY)?;
        // This code is unlikely to work after running for a while and physical memory is more
        // fragmented than early during boot. `ContiguousPooledMemoryAllocator` handles that case
        // by keeping a separate pool of contiguous memory.
        let result_parent_vmo = {
            let Some(owner_rc) = self.owner.upgrade() else {
                log::error!("zx::Vmo::create_contiguous() unavailable: owner dropped");
                return Err(zx::Status::NO_MEMORY);
            };
            let owner = owner_rc.borrow();
            let Some(bti) = owner.bti() else {
                log::error!("zx::Vmo::create_contiguous() unavailable: no BTI initialized");
                return Err(zx::Status::NO_MEMORY);
            };
            zx::Vmo::create_contiguous(bti, size_usize, alignment_log2)
        }
        .map_err(|status| {
            log::error!(
                "zx::Vmo::create_contiguous() failed - raw_vmo_size: {raw_vmo_size} status: {status}"
            );
            // Sanitize to NO_MEMORY regardless of why.
            zx::Status::NO_MEMORY
        })?;
        let _ = result_parent_vmo.set_name(&zx::Name::new_lossy("Sysmem-contig-core"));
        Ok(result_parent_vmo)
    }

    fn delete(&mut self, _parent_vmo: zx::Vmo) {
        // Drop `parent_vmo`.
    }

    fn heap_properties(&self) -> &fhw_sysmem::HeapProperties {
        &self.heap_properties
    }

    fn add_destroy_callback(&mut self, key: u64, callback: Box<dyn FnOnce()>) {
        self.destroy_callbacks.add(key, callback);
    }

    fn remove_destroy_callback(&mut self, key: u64) {
        self.destroy_callbacks.remove(key);
    }

    // Since this allocator only allocates independent VMOs, it can always claim `is_empty() == true`.
    fn is_empty(&self) -> bool {
        true
    }

    fn id(&self) -> u64 {
        self.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoBtiOwner {
        inspector: inspect::Inspector,
        metrics: SysmemMetrics,
    }

    impl NoBtiOwner {
        fn new() -> Self {
            Self { inspector: inspect::Inspector::default(), metrics: SysmemMetrics::new() }
        }
    }

    impl MemoryAllocatorOwner for NoBtiOwner {
        fn heap_node(&self) -> &inspect::Node {
            self.inspector.root()
        }

        fn bti(&self) -> Option<&zx::Bti> {
            None
        }

        fn create_physical_vmo(&self, _base: u64, _size: u64) -> Result<zx::Vmo, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn snapshot_annotation_register(&mut self) -> Option<&mut SnapshotAnnotationRegister> {
            None
        }

        fn metrics(&mut self) -> &mut SysmemMetrics {
            &mut self.metrics
        }
    }

    #[fuchsia::test]
    fn contiguous_system_ram_allocate_without_bti_returns_no_memory() {
        let owner: std::rc::Rc<RefCell<dyn MemoryAllocatorOwner>> =
            std::rc::Rc::new(RefCell::new(NoBtiOwner::new()));
        let mut allocator = ContiguousSystemRamMemoryAllocator::new(std::rc::Rc::downgrade(&owner));
        let page = u64::from(zx::system_get_page_size());
        let settings = fsysmem2::SingleBufferSettings {
            buffer_settings: Some(fsysmem2::BufferMemorySettings {
                raw_vmo_size: Some(page),
                size_bytes: Some(page),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            allocator.allocate(page, None, &settings, Some("no-bti"), 1, 0),
            Err(zx::Status::NO_MEMORY)
        );
    }

    #[fuchsia::test]
    fn heap_key_borrowed_lookup_matches_owned_key() {
        let mut hash = HashMap::new();
        let mut btree = BTreeMap::new();
        hash.insert(HeapKey::new("HEAP_A", 7), 100u32);
        hash.insert(HeapKey::new("HEAP_B", 9), 200u32);
        btree.insert(HeapKey::new("HEAP_A", 7), 100u32);
        btree.insert(HeapKey::new("HEAP_B", 9), 200u32);

        assert_eq!(HeapKey::get_from_hash(&hash, "HEAP_A", 7), Some(&100));
        assert_eq!(HeapKey::get_from_hash(&hash, "HEAP_A", 8), None);
        assert!(HeapKey::contains_in_hash(&hash, "HEAP_B", 9));
        assert_eq!(HeapKey::get_from_btree(&btree, "HEAP_B", 9), Some(&200));

        let heap = sysmem_version::make_heap("HEAP_A", 7);
        assert_eq!(HeapKey::get_heap_from_hash(&hash, &heap), Some(&100));
        assert!(HeapKey::contains_heap_in_hash(&hash, &heap));
        assert_eq!(HeapKey::get_heap_from_btree(&btree, &heap), Some(&100));
        assert_eq!(HeapKey::remove_heap_from_hash(&mut hash, &heap), Some(100));
        assert!(!HeapKey::contains_heap_in_hash(&hash, &heap));
    }
}
