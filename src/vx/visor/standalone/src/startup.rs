// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Standalone `processargs` startup handle & namespace storage
//! (`#![forbid(unsafe_code)]`).
//!
//! Parses a Zircon `zx_proc_args_t` bootstrap channel message once (closing the
//! bootstrap channel unconditionally via RAII), withholds `PA_VMAR_ROOT` for
//! standalone heap creation, and stores all remaining `PA_*` startup handles
//! and `PA_NS_DIR` namespace entries in RAII [`NullableHandle`] slots with
//! one-shot move semantics and leak-free [`StandaloneStartupCtx::drain_handles`].
#![forbid(unsafe_code)]

use core::mem::{align_of, size_of};

use vx_core::slice::read_u32_le;
use vx_processargs::{
    PA_NS_DIR, PA_VMAR_ROOT, ZX_PROCARGS_HEADER_SIZE, pa_hnd, pa_hnd_arg, pa_hnd_type,
    validate_header_fields,
};
use vx_zx::{Channel, NullableHandle, Vmar};

/// Maximum `processargs` message byte length supported by
/// [`StandaloneStartupCtx::parse_bootstrap_message`] and
/// [`StandaloneStartupCtx::parse_bootstrap_channel_with_buf`] (`4 KiB`),
/// accommodating real `component_manager` messages with args, environ, and up
/// to `16` namespace directory paths.
pub const BOOTSTRAP_BUF_CAP: usize = 4096;

/// Scratch buffer capacity (`4 KiB`) used by initial-stack bootstrap helpers
/// ([`crate::StandaloneRuntime::bootstrap_into_guarded_region`] and
/// [`StandaloneStartupCtx::parse_bootstrap_channel`]), matching
/// [`BOOTSTRAP_BUF_CAP`] so real `component_manager` messages up to 4 KiB
/// succeed on `vx_rust_binary`'s 64 KiB initial stack (`-z stack-size=65536`).
pub const INITIAL_BOOTSTRAP_BUF_CAP: usize = BOOTSTRAP_BUF_CAP;

/// Maximum number of non-namespace startup handles retained in
/// [`StandaloneStartupCtx`].
pub const MAX_STARTUP_HANDLES: usize = 64;

/// Maximum number of namespace directory entries retained in
/// [`StandaloneStartupCtx`].
pub const MAX_NS_ENTRIES: usize = 16;

/// Maximum byte length of a single namespace mount path (e.g. `"/svc"`).
pub const MAX_NS_PATH_LEN: usize = 64;

/// ABI-aware fallible error enum for standalone bootstrap and runtime lifecycle
/// operations (`#[repr(usize)]`, non-zero discriminants, zero `SRET(x8)`).
#[curry::stable]
#[repr(usize)]
#[derive(Copy, Clone, Eq, PartialEq)]
#[cfg_attr(not(target_arch = "aarch64"), derive(Debug))]
pub enum StandaloneError {
    /// Bootstrap channel handle was invalid or `zx_channel_read` failed.
    BadBootstrapChannel = 1,
    /// Bootstrap message failed `processargs` header or names-table validation.
    InvalidBootstrap = 2,
    /// Required `PA_VMAR_ROOT` handle was missing from the bootstrap message.
    MissingRootVmar = 3,
    /// Invalid configuration or invalid runtime page size.
    InvalidConfig = 4,
    /// Underlying Zircon VMAR/VMO/handle syscall failed.
    ZirconError = 5,
    /// `visor_heap::Heap` initialization or tenant registration failed.
    HeapInitFailed = 6,
    /// Runtime is already initialized or in an invalid lifecycle state.
    BadState = 7,
}

const _: () = assert!(size_of::<StandaloneError>() == size_of::<usize>());
const _: () = assert!(size_of::<Result<(), StandaloneError>>() == size_of::<usize>());
const _: () = assert!(size_of::<Result<usize, StandaloneError>>() == 2 * size_of::<usize>());

/// One owned startup handle slot (`PA_HND(type, arg)` + RAII [`NullableHandle`]).
#[curry::opaque(drop = Self::reset_info, align = 4)]
#[repr(C)]
pub struct StartupHandleEntry {
    /// Packed `PA_HND(type, arg)` tag (`0` when empty or consumed).
    pub(crate) info: u32,
    /// Owned RAII Zircon handle (`ZX_HANDLE_INVALID` when empty or consumed).
    #[owned]
    pub(crate) handle: NullableHandle,
}

const _: () = assert!(size_of::<StartupHandleEntry>() == 8);
const _: () = assert!(align_of::<StartupHandleEntry>() == 4);

impl StartupHandleEntry {
    /// Empty, invalid startup handle slot (all-zero bit pattern).
    #[inline(always)]
    pub const fn empty() -> Self {
        Self { info: 0, handle: core::mem::ManuallyDrop::new(NullableHandle::invalid()) }
    }

    /// Pre-drop hook invoked by `#[curry::opaque(drop = Self::reset_info)]`.
    #[inline(always)]
    fn reset_info(&mut self) {
        self.info = 0;
    }

    /// Return the packed `PA_HND(type, arg)` tag (`0` when empty or consumed).
    #[inline(always)]
    pub const fn info(&self) -> u32 {
        self.info
    }

    /// Borrow the owned [`NullableHandle`].
    #[inline(always)]
    pub fn handle(&self) -> &NullableHandle {
        &self.handle
    }

    /// Move out the owned [`NullableHandle`], leaving [`NullableHandle::invalid()`].
    #[inline(always)]
    pub fn take_handle(&mut self) -> NullableHandle {
        self.info = 0;
        self.handle.take()
    }
}

/// One owned namespace directory entry (mount path + RAII [`NullableHandle`]).
#[curry::opaque(drop = Self::reset_metadata, align = 4)]
#[repr(C)]
pub struct NamespaceEntry {
    /// Owned RAII directory channel handle (`ZX_HANDLE_INVALID` when empty or consumed).
    #[owned]
    pub(crate) handle: NullableHandle,
    /// Valid byte length inside [`NamespaceEntry::path`].
    pub(crate) path_len: u16,
    /// `true` iff this entry holds a parsed namespace mount path.
    pub(crate) occupied: bool,
    _pad: u8,
    /// UTF-8 / byte mount path (e.g. `b"/svc"`).
    pub(crate) path: [u8; MAX_NS_PATH_LEN],
}

const _: () = assert!(size_of::<NamespaceEntry>() == 72);
const _: () = assert!(align_of::<NamespaceEntry>() == 4);

impl NamespaceEntry {
    /// Empty, unoccupied namespace entry (all-zero bit pattern).
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            handle: core::mem::ManuallyDrop::new(NullableHandle::invalid()),
            path_len: 0,
            occupied: false,
            _pad: 0,
            path: [0u8; MAX_NS_PATH_LEN],
        }
    }

    /// Pre-drop hook invoked by `#[curry::opaque(drop = Self::reset_metadata)]`.
    #[inline(always)]
    fn reset_metadata(&mut self) {
        self.path_len = 0;
        self.occupied = false;
    }

    /// Return `true` iff this entry holds a parsed namespace mount path.
    #[inline(always)]
    pub const fn is_occupied(&self) -> bool {
        self.occupied
    }

    /// Borrow the owned directory channel [`NullableHandle`].
    #[inline(always)]
    pub fn handle(&self) -> &NullableHandle {
        &self.handle
    }

    /// Move out the owned directory channel [`NullableHandle`].
    #[inline(always)]
    pub fn take_handle(&mut self) -> NullableHandle {
        self.handle.take()
    }

    /// Borrow the valid mount path bytes if this entry is occupied.
    #[inline(always)]
    pub fn path_bytes(&self) -> Option<&[u8]> {
        if !self.occupied {
            return None;
        }
        self.path.get(..self.path_len as usize)
    }
}

/// Standalone process startup context referenced by `VisorContext::startup`.
///
/// Owns all parsed `PA_*` startup handles (excluding `PA_VMAR_ROOT`), all
/// `PA_NS_DIR` namespace directory handles, and (when allocated by
/// [`crate::StandaloneRuntime`]) the standalone heap's owned compact sub-VMAR
/// handle so [`crate::__vx_exit`] can tear down 100% of kernel handles and
/// sub-VMAR mappings via `tpidr_el0` alone.
///
/// Every field has a valid all-zero representation so fresh zeroed guarded
/// regions can be initialized cleanly in place.
#[curry::opaque(drop = Self::drain_handles, align = 4)]
#[repr(C)]
pub struct StandaloneStartupCtx {
    // Kept in `ManuallyDrop` directly rather than `#[owned]` (and drained in
    // place by `Self::drain_handles`): `[T; 64]` has no `Default` impl, and
    // this avoids staging ~1.6 KiB through `core::mem::take` on the stack.
    // `owned_heap_vmar` stays `#[owned]` so generated `sealed_drop` closes it
    // without `zx_vmar_destroy` (normal `StandaloneRuntime::teardown` destroys
    // the heap and takes/destroys the VMAR first).
    handles: core::mem::ManuallyDrop<[StartupHandleEntry; MAX_STARTUP_HANDLES]>,
    ns_entries: core::mem::ManuallyDrop<[NamespaceEntry; MAX_NS_ENTRIES]>,
    #[owned]
    owned_heap_vmar: Vmar,
    handle_count: u16,
    ns_count: u16,
}

/// Validate the `zx_proc_args_t` header in `msg` for `nhandles` transferred
/// handles, writing `(names_off, names_num)` to the out-parameters and
/// returning `Some(hi_off)` on success.
#[curry::verified]
pub(crate) fn validate_bootstrap_header(
    msg: &[u8],
    nhandles: usize,
    out_names_off: &mut u32,
    out_names_num: &mut u32,
) -> Option<usize> {
    *out_names_off = 0;
    *out_names_num = 0;
    if msg.len() < (ZX_PROCARGS_HEADER_SIZE as usize)
        || msg.len() > BOOTSTRAP_BUF_CAP
        || nhandles > MAX_STARTUP_HANDLES
    {
        return None;
    }
    let protocol = read_u32_le(msg, 0)?;
    let version = read_u32_le(msg, 4)?;
    let raw_hi_off = read_u32_le(msg, 8)?;
    let hi_off = validate_header_fields(protocol, version, raw_hi_off, msg.len(), nhandles)?;
    *out_names_off = read_u32_le(msg, 28)?;
    *out_names_num = read_u32_le(msg, 32)?;
    Some(hi_off)
}

/// Read one `processargs` message from `bootstrap` (closing `bootstrap`
/// unconditionally via RAII) into caller-provided `buf` and `handles`, writing
/// `(nbytes, nhandles)` to out-parameters.
#[curry::verified]
pub(crate) fn read_bootstrap_channel(
    bootstrap: Channel,
    buf: &mut [u8],
    handles: &mut [NullableHandle; MAX_STARTUP_HANDLES],
    out_nbytes: &mut usize,
    out_nhandles: &mut usize,
) -> Result<(), StandaloneError> {
    *out_nbytes = 0;
    *out_nhandles = 0;
    if bootstrap.is_invalid() || buf.is_empty() || buf.len() > BOOTSTRAP_BUF_CAP {
        return Err(StandaloneError::BadBootstrapChannel);
    }
    let read_res = bootstrap.read(buf, handles);
    drop(bootstrap);
    let Ok((nbytes, nhandles)) = read_res else {
        return Err(StandaloneError::BadBootstrapChannel);
    };
    *out_nbytes = nbytes;
    *out_nhandles = nhandles;
    Ok(())
}

/// Phase-1 bootstrap helper: validate the `processargs` header in `msg` and
/// extract the first `PA_HND(PA_VMAR_ROOT, 0)` handle from `handles[..nhandles]`
/// into `out_vmar_root` (dropping any duplicate `PA_VMAR_ROOT` handles and
/// leaving all non-root handles untouched in `handles` for phase-2 parsing).
#[curry::verified]
pub(crate) fn extract_root_vmar_from_bootstrap(
    msg: &[u8],
    handles: &mut [NullableHandle; MAX_STARTUP_HANDLES],
    nhandles: usize,
    out_vmar_root: &mut Vmar,
) -> Result<(), StandaloneError> {
    *out_vmar_root = Vmar::invalid();
    let mut names_off: u32 = 0;
    let mut names_num: u32 = 0;
    let Some(hi_off) = validate_bootstrap_header(msg, nhandles, &mut names_off, &mut names_num)
    else {
        return Err(StandaloneError::InvalidBootstrap);
    };
    let target_vmar_root = pa_hnd(PA_VMAR_ROOT, 0);
    let mut i: usize = 0;
    while i < nhandles {
        let Some(info) = read_u32_le(msg, hi_off + (i << 2)) else {
            break;
        };
        if pa_hnd_type(info) == PA_VMAR_ROOT {
            if let Some(slot) = handles.get_mut(i) {
                let h = slot.take();
                if info == target_vmar_root && out_vmar_root.is_invalid() && !h.is_invalid() {
                    *out_vmar_root = Vmar::from_handle(h);
                }
            }
        }
        i += 1;
    }
    if out_vmar_root.is_invalid() {
        return Err(StandaloneError::MissingRootVmar);
    }
    Ok(())
}

/// Parse one NUL-terminated path starting at `*pos` in `msg` into `dst`,
/// advancing `*pos` past the NUL terminator.
#[curry::verified]
fn parse_one_ns_name(
    msg: &[u8],
    pos: &mut usize,
    dst: &mut NamespaceEntry,
) -> Result<(), StandaloneError> {
    let mut len: usize = 0;
    loop {
        let Some(&b) = msg.get(*pos) else {
            return Err(StandaloneError::InvalidBootstrap);
        };
        *pos += 1;
        if b == 0 {
            break;
        }
        let Some(slot) = dst.path.get_mut(len) else {
            return Err(StandaloneError::InvalidBootstrap);
        };
        *slot = b;
        len += 1;
    }
    if len == 0 {
        return Err(StandaloneError::InvalidBootstrap);
    }
    dst.path_len = len as u16;
    dst.occupied = true;
    *dst.handle = NullableHandle::invalid();
    Ok(())
}

impl StandaloneStartupCtx {
    /// Const empty startup context with zero live handles.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            handles: core::mem::ManuallyDrop::new(
                [const { StartupHandleEntry::empty() }; MAX_STARTUP_HANDLES],
            ),
            ns_entries: core::mem::ManuallyDrop::new(
                [const { NamespaceEntry::empty() }; MAX_NS_ENTRIES],
            ),
            owned_heap_vmar: core::mem::ManuallyDrop::new(Vmar::invalid()),
            handle_count: 0,
            ns_count: 0,
        }
    }

    /// Close all remaining unconsumed startup handles and namespace directory
    /// handles via RAII and reset table counts to `0`.
    ///
    /// Does not touch `owned_heap_vmar` so callers can order `heap.destroy()`
    /// before `owned_heap_vmar.destroy()`.
    #[curry::verified]
    pub fn drain_handles(&mut self) {
        let mut i: usize = 0;
        while i < MAX_STARTUP_HANDLES {
            if let Some(entry) = self.handles.get_mut(i) {
                entry.info = 0;
                *entry.handle = NullableHandle::invalid();
            }
            i += 1;
        }
        self.handle_count = 0;

        let mut n: usize = 0;
        while n < MAX_NS_ENTRIES {
            if let Some(ns) = self.ns_entries.get_mut(n) {
                *ns.handle = NullableHandle::invalid();
                ns.path_len = 0;
                ns.occupied = false;
            }
            n += 1;
        }
        self.ns_count = 0;
    }

    /// Record a standalone-owned compact sub-VMAR handle so
    /// [`crate::__vx_exit`] and [`crate::StandaloneRuntime::teardown`] can call
    /// `zx_vmar_destroy` after `visor_heap::Heap::destroy`.
    #[inline(always)]
    pub(crate) fn set_owned_heap_vmar(&mut self, vmar: Vmar) {
        *self.owned_heap_vmar = vmar;
    }

    /// Move out the owned compact sub-VMAR handle (leaving `Vmar::invalid()`).
    #[inline(always)]
    pub(crate) fn take_owned_heap_vmar(&mut self) -> Vmar {
        core::mem::replace(&mut *self.owned_heap_vmar, Vmar::invalid())
    }

    /// Return `true` iff an owned compact sub-VMAR handle is currently tracked.
    #[curry::verified]
    pub fn has_owned_heap_vmar(&self) -> bool {
        !self.owned_heap_vmar.is_invalid()
    }

    /// Parse `names_num` NUL-terminated namespace paths starting at `names_off`.
    #[curry::verified]
    fn parse_ns_names(
        &mut self,
        msg: &[u8],
        names_off: u32,
        names_num: u32,
    ) -> Result<(), StandaloneError> {
        if names_num == 0 {
            self.ns_count = 0;
            return Ok(());
        }
        let off = names_off as usize;
        let num = names_num as usize;
        if off < (ZX_PROCARGS_HEADER_SIZE as usize)
            || off > msg.len()
            || num > MAX_NS_ENTRIES
            || msg.len() - off < num
        {
            return Err(StandaloneError::InvalidBootstrap);
        }
        let mut pos = off;
        let mut idx: usize = 0;
        while idx < num {
            let Some(ns) = self.ns_entries.get_mut(idx) else {
                return Err(StandaloneError::InvalidBootstrap);
            };
            parse_one_ns_name(msg, &mut pos, ns)?;
            idx += 1;
        }
        self.ns_count = num as u16;
        Ok(())
    }

    /// Insert one parsed non-root handle `(info, h)` into `self` (or drop it
    /// cleanly via RAII if duplicate/out-of-range).
    #[curry::verified]
    fn insert_parsed_handle(&mut self, info: u32, h: NullableHandle) {
        if pa_hnd_type(info) == PA_NS_DIR {
            let ns_idx = pa_hnd_arg(info) as usize;
            if ns_idx < (self.ns_count as usize) {
                if let Some(ns) = self.ns_entries.get_mut(ns_idx) {
                    if ns.occupied && ns.handle.is_invalid() {
                        *ns.handle = h;
                    }
                }
            }
            return;
        }
        let dst_idx = self.handle_count as usize;
        if let Some(dst) = self.handles.get_mut(dst_idx) {
            dst.info = info;
            *dst.handle = h;
            self.handle_count = (dst_idx + 1) as u16;
        }
    }

    /// Distribute `handles[..nhandles]` according to the validated
    /// `handle_info_off` table, moving the first `PA_HND(PA_VMAR_ROOT, 0)`
    /// handle into `out_vmar_root`, dropping any extra `PA_VMAR_ROOT` handles,
    /// and storing all remaining handles in `self`.
    #[curry::verified]
    fn distribute_handles(
        &mut self,
        msg: &[u8],
        hi_off: usize,
        handles: &mut [NullableHandle],
        nhandles: usize,
        out_vmar_root: &mut Vmar,
    ) {
        let target_vmar_root = pa_hnd(PA_VMAR_ROOT, 0);
        let mut i: usize = 0;
        while i < nhandles {
            let Some(info) = read_u32_le(msg, hi_off + (i << 2)) else {
                break;
            };
            let Some(slot) = handles.get_mut(i) else {
                break;
            };
            let h = slot.take();
            if h.is_invalid() {
                i += 1;
                continue;
            }
            if pa_hnd_type(info) == PA_VMAR_ROOT {
                if info == target_vmar_root && out_vmar_root.is_invalid() {
                    *out_vmar_root = Vmar::from_handle(h);
                }
            } else {
                self.insert_parsed_handle(info, h);
            }
            i += 1;
        }
    }

    /// Validate and parse a `zx_proc_args_t` bootstrap message in `msg` with
    /// transferred `handles[..nhandles]`, populating `self` and writing any
    /// `PA_VMAR_ROOT` handle to `out_vmar_root`.
    ///
    /// On error, drains `self` and resets `*out_vmar_root = Vmar::invalid()` so
    /// zero handles leak (caller's remaining `handles` slice closes via RAII).
    #[curry::verified]
    pub fn parse_bootstrap_message(
        &mut self,
        msg: &[u8],
        handles: &mut [NullableHandle],
        nhandles: usize,
        out_vmar_root: &mut Vmar,
    ) -> Result<(), StandaloneError> {
        self.drain_handles();
        *out_vmar_root = Vmar::invalid();
        if nhandles > handles.len() {
            return Err(StandaloneError::InvalidBootstrap);
        }
        let mut names_off: u32 = 0;
        let mut names_num: u32 = 0;
        let Some(hi_off) = validate_bootstrap_header(msg, nhandles, &mut names_off, &mut names_num)
        else {
            return Err(StandaloneError::InvalidBootstrap);
        };
        if let Err(err) = self.parse_ns_names(msg, names_off, names_num) {
            self.drain_handles();
            return Err(err);
        }
        self.distribute_handles(msg, hi_off, handles, nhandles, out_vmar_root);
        Ok(())
    }

    /// Read the `processargs` message from `bootstrap` using caller-provided
    /// scratch buffer `buf` (up to [`BOOTSTRAP_BUF_CAP`] = 4 KiB), closing
    /// `bootstrap` unconditionally via RAII, validating the message,
    /// populating `self`, and writing any `PA_VMAR_ROOT` handle to
    /// `out_vmar_root`.
    #[curry::verified]
    pub fn parse_bootstrap_channel_with_buf(
        &mut self,
        bootstrap: Channel,
        buf: &mut [u8],
        out_vmar_root: &mut Vmar,
    ) -> Result<(), StandaloneError> {
        self.drain_handles();
        *out_vmar_root = Vmar::invalid();
        let mut handles = [const { NullableHandle::invalid() }; MAX_STARTUP_HANDLES];
        let mut nbytes: usize = 0;
        let mut nhandles: usize = 0;
        read_bootstrap_channel(bootstrap, buf, &mut handles, &mut nbytes, &mut nhandles)?;
        let Some(msg) = buf.get(..nbytes) else {
            return Err(StandaloneError::InvalidBootstrap);
        };
        self.parse_bootstrap_message(msg, &mut handles, nhandles, out_vmar_root)
    }

    /// Read the `processargs` message from `bootstrap` into a bounded
    /// [`INITIAL_BOOTSTRAP_BUF_CAP`]-byte stack buffer (closing `bootstrap`
    /// unconditionally via RAII), validate it, populate `self`, and write any
    /// `PA_VMAR_ROOT` handle to `out_vmar_root`.
    #[curry::verified]
    pub fn parse_bootstrap_channel(
        &mut self,
        bootstrap: Channel,
        out_vmar_root: &mut Vmar,
    ) -> Result<(), StandaloneError> {
        let mut buf = [0u8; INITIAL_BOOTSTRAP_BUF_CAP];
        self.parse_bootstrap_channel_with_buf(bootstrap, &mut buf, out_vmar_root)
    }

    /// Manually insert a single startup handle `(info, handle)` into `self`
    /// (rejecting `PA_VMAR_ROOT` and `PA_NS_DIR`, closing `handle` on failure).
    #[curry::verified]
    pub fn push_handle(
        &mut self,
        info: u32,
        handle: NullableHandle,
    ) -> Result<(), StandaloneError> {
        let htype = pa_hnd_type(info);
        if handle.is_invalid() || htype == PA_VMAR_ROOT || htype == PA_NS_DIR {
            return Err(StandaloneError::InvalidConfig);
        }
        let idx = self.handle_count as usize;
        let Some(slot) = self.handles.get_mut(idx) else {
            return Err(StandaloneError::BadState);
        };
        slot.info = info;
        *slot.handle = handle;
        self.handle_count = (idx + 1) as u16;
        Ok(())
    }

    /// Manually register a namespace directory `(path, dir)` in `self`,
    /// returning its assigned `PA_NS_DIR` index (`0..MAX_NS_ENTRIES`) and
    /// closing `dir` via RAII on any error.
    #[curry::verified]
    pub fn push_namespace_dir(
        &mut self,
        path: &[u8],
        dir: Channel,
    ) -> Result<usize, StandaloneError> {
        if dir.is_invalid() || path.is_empty() || path.len() > MAX_NS_PATH_LEN {
            return Err(StandaloneError::InvalidConfig);
        }
        let idx = self.ns_count as usize;
        let Some(ns) = self.ns_entries.get_mut(idx) else {
            return Err(StandaloneError::BadState);
        };
        let mut i: usize = 0;
        while i < path.len() {
            if let (Some(&b), Some(dst)) = (path.get(i), ns.path.get_mut(i)) {
                *dst = b;
            }
            i += 1;
        }
        ns.path_len = path.len() as u16;
        ns.occupied = true;
        *ns.handle = dir.into_handle();
        self.ns_count = (idx + 1) as u16;
        Ok(idx)
    }

    /// Take the namespace directory handle at index `ns_idx` (one-shot move).
    #[curry::verified]
    fn take_ns_handle_by_index(&mut self, ns_idx: u16) -> Option<NullableHandle> {
        let idx = ns_idx as usize;
        if idx >= (self.ns_count as usize) {
            return None;
        }
        let ns = self.ns_entries.get_mut(idx)?;
        if !ns.occupied || ns.handle.is_invalid() {
            return None;
        }
        Some(ns.handle.take())
    }

    /// Take the first unconsumed startup handle matching `info` (one-shot move).
    ///
    /// Supports both standard `PA_*` handles and `PA_HND(PA_NS_DIR, idx)`.
    /// `PA_VMAR_ROOT` is never stored in [`StandaloneStartupCtx`], so querying
    /// it always returns `None`.
    #[curry::verified]
    pub fn take_handle(&mut self, info: u32) -> Option<NullableHandle> {
        if pa_hnd_type(info) == PA_NS_DIR {
            return self.take_ns_handle_by_index(pa_hnd_arg(info));
        }
        let limit = self.handle_count as usize;
        let mut i: usize = 0;
        while i < limit {
            if let Some(entry) = self.handles.get_mut(i) {
                if entry.info == info && !entry.handle.is_invalid() {
                    let h = entry.handle.take();
                    entry.info = 0;
                    return Some(h);
                }
            }
            i += 1;
        }
        None
    }

    /// Take the unconsumed namespace directory [`Channel`] mounted at `path`
    /// (one-shot move).
    #[curry::verified]
    pub fn take_namespace_dir(&mut self, path: &[u8]) -> Option<Channel> {
        if path.is_empty() || path.len() > MAX_NS_PATH_LEN {
            return None;
        }
        let limit = self.ns_count as usize;
        let mut i: usize = 0;
        while i < limit {
            if let Some(ns) = self.ns_entries.get_mut(i) {
                if ns.occupied && !ns.handle.is_invalid() && (ns.path_len as usize) == path.len() {
                    if let Some(entry_path) = ns.path.get(..path.len()) {
                        if entry_path == path {
                            let h = ns.handle.take();
                            return Some(Channel::from_handle(h));
                        }
                    }
                }
            }
            i += 1;
        }
        None
    }

    /// Return the total number of live unconsumed startup and namespace handles
    /// currently held by `self` (excluding `owned_heap_vmar`).
    #[curry::verified]
    pub fn live_handle_count(&self) -> usize {
        let mut count: usize = 0;
        let mut i: usize = 0;
        let h_limit = self.handle_count as usize;
        while i < h_limit {
            if let Some(entry) = self.handles.get(i) {
                if !entry.handle.is_invalid() {
                    count += 1;
                }
            }
            i += 1;
        }
        let mut n: usize = 0;
        let n_limit = self.ns_count as usize;
        while n < n_limit {
            if let Some(ns) = self.ns_entries.get(n) {
                if ns.occupied && !ns.handle.is_invalid() {
                    count += 1;
                }
            }
            n += 1;
        }
        count
    }

    /// Return the number of registered namespace entries.
    #[inline(always)]
    pub const fn ns_count(&self) -> usize {
        self.ns_count as usize
    }
}
