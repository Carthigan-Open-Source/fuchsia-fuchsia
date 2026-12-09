// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::file::ErofsFile;
use fuchsia_async as fasync;
use refaults_vmo::{AtomicBitVec, PageFaultCounter};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};
use zx::sys::zx_page_request_command_t::{ZX_PAGER_VMO_COMPLETE, ZX_PAGER_VMO_READ};

const READAHEAD_ALIGNMENT: u64 = 128 * 1024;

/// Manages the in-memory lifecycle of an active pager-backed file.
///
/// To prevent memory leaks, the pager receiver initially holds files as `Weak` references. When a
/// client checks out a VMO (e.g., via `get_backing_memory`), this is upgraded to `Strong` so the
/// file and its metadata are not dropped while actively mapped. Once the client closes all VMO
/// handles, Zircon's `VMO_ZERO_CHILDREN` signal downgrades this back to `Weak`, allowing cleanup
/// if no other system handles are open.
pub enum FileHolder {
    Strong(Arc<ErofsFile>),
    Weak(Weak<ErofsFile>),
}

/// A wrapper around Zircon's `zx::Pager`.
pub struct ErofsPager {
    pager: Arc<zx::Pager>,
    registrations: Mutex<HashMap<u64, fasync::ReceiverRegistration<ErofsPacketReceiver>>>,
    page_fault_counter: Arc<PageFaultCounter>,
}

impl ErofsPager {
    /// Creates a new ErofsPager.
    pub fn new() -> Result<Self, zx::Status> {
        let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty())?);
        let page_fault_counter = Arc::new(PageFaultCounter::new()?);
        Ok(Self { pager, registrations: Mutex::new(HashMap::new()), page_fault_counter })
    }

    pub fn page_fault_counter(&self) -> &PageFaultCounter {
        &self.page_fault_counter
    }

    /// Creates a pager-backed VMO and registers its packet receiver, returning the VMO and its
    /// receiver registration key.
    pub fn create_vmo(
        &self,
        file: Weak<ErofsFile>,
        initial_size: u64,
    ) -> Result<(zx::Vmo, u64), zx::Status> {
        storage_trace::duration!("storage", "ErofsPager::create_vmo", "size" => initial_size);
        let receiver = ErofsPacketReceiver {
            file: Mutex::new(FileHolder::Weak(file)),
            pager: self.pager.clone(),
            chunks_supplied: AtomicBitVec::new(initial_size.div_ceil(READAHEAD_ALIGNMENT)),
            page_fault_counter: self.page_fault_counter.clone(),
        };

        let registration = fasync::EHandle::local().register_receiver(receiver);
        let key = registration.key();

        let vmo = self
            .pager
            .create_vmo(zx::VmoOptions::empty(), fasync::EHandle::local().port(), key, initial_size)
            .map_err(|e| {
                log::error!("self.pager.create_vmo failed: {:?}", e);
                e
            })?;

        self.registrations.lock().unwrap().insert(key, registration);
        Ok((vmo, key))
    }

    /// Instructs the pager to watch for the `VMO_ZERO_CHILDREN` signal on `vmo` for `key`.
    ///
    /// If the file is currently held weakly by the packet receiver, this method upgrades it to a
    /// `Strong` reference to prevent the file from being deallocated while clients have active
    /// mappings, and registers the signal wait on `vmo`. Returns `Ok(true)` if a transition to
    /// `Strong` occurred.
    pub fn watch_for_zero_children(&self, key: u64, vmo: &zx::Vmo) -> Result<bool, zx::Status> {
        let registrations = self.registrations.lock().unwrap();
        let registration = registrations.get(&key).ok_or(zx::Status::BAD_STATE)?;
        let mut file_holder = registration.receiver().file.lock().unwrap();
        match &*file_holder {
            FileHolder::Weak(weak) => {
                let strong = weak.upgrade().ok_or(zx::Status::BAD_STATE)?;
                vmo.wait_async(
                    fasync::EHandle::local().port(),
                    key,
                    zx::Signals::VMO_ZERO_CHILDREN,
                    zx::WaitAsyncOpts::empty(),
                )?;
                *file_holder = FileHolder::Strong(strong);
                Ok(true)
            }
            FileHolder::Strong(_) => Ok(false),
        }
    }

    /// Unregisters and drops the packet receiver registration for `key`.
    pub fn unregister(&self, key: u64) {
        let registration = self.registrations.lock().unwrap().remove(&key);
        drop(registration);
    }
}

/// Receives pager packets and serves page requests from the kernel.
pub struct ErofsPacketReceiver {
    pub(crate) file: Mutex<FileHolder>,
    pager: Arc<zx::Pager>,
    chunks_supplied: AtomicBitVec,
    page_fault_counter: Arc<PageFaultCounter>,
}

impl ErofsPacketReceiver {
    fn get_file(&self) -> Result<Arc<ErofsFile>, zx::Status> {
        let holder = self.file.lock().unwrap();
        match &*holder {
            FileHolder::Strong(strong) => Ok(strong.clone()),
            FileHolder::Weak(weak) => weak.upgrade().ok_or(zx::Status::BAD_STATE),
        }
    }

    fn page_in(&self, range: Range<u64>) -> Result<(), zx::Status> {
        let file = self.get_file()?;
        storage_trace::duration!(
            "storage",
            "ErofsPager::page_in",
            "nid" => file.node().nid(),
            "offset" => range.start,
            "len" => range.end - range.start
        );

        // Clamp to VMO size to avoid supplying pages out of bounds.
        let vmo_size = file.vmo().get_size()?;
        assert!(!range.is_empty() && range.end <= vmo_size);

        // Align the read to 128 KiB slots (readahead) and clamp to VMO size.
        let readahead_start = (range.start / READAHEAD_ALIGNMENT) * READAHEAD_ALIGNMENT;
        let readahead_end = std::cmp::min(
            ((range.end + READAHEAD_ALIGNMENT - 1) / READAHEAD_ALIGNMENT) * READAHEAD_ALIGNMENT,
            vmo_size,
        );

        let len = readahead_end - readahead_start;

        // TODO(https://fxbug.dev/521911087): Use a pre-allocated mmapped transfer buffer to page
        // in data instead of allocating a buffer and copying data multiple times.
        let mut buf = vec![0u8; len as usize];
        let read_bytes =
            file.fs().read_file_range(file.node(), readahead_start, &mut buf).map_err(|e| {
                log::error!("Read EROFS file range failed: {:?}", e);
                e.to_status()
            })?;

        if read_bytes < buf.len() {
            buf[read_bytes..].fill(0);
        }

        let aux_vmo = zx::Vmo::create(len)?;
        aux_vmo.write(&buf, 0)?;

        self.record_faults(readahead_start..readahead_end);
        self.pager.supply_pages(file.vmo(), readahead_start..readahead_end, &aux_vmo, 0)?;
        Ok(())
    }

    fn record_faults(&self, range: Range<u64>) {
        let page_size = zx::system_get_page_size() as u64;
        let total_pages = (range.end - range.start) / page_size;
        if total_pages > 0 {
            self.page_fault_counter.increment_faults(total_pages, Ordering::Relaxed);
        }

        let pages_per_chunk = READAHEAD_ALIGNMENT / page_size;
        let first_chunk = range.start / READAHEAD_ALIGNMENT;
        let full_end_chunk = range.end / READAHEAD_ALIGNMENT;

        let mut resupplied_pages =
            self.chunks_supplied.test_and_set_range(first_chunk, full_end_chunk) * pages_per_chunk;

        let trailing_pages = (range.end % READAHEAD_ALIGNMENT) / page_size;
        if trailing_pages > 0 {
            resupplied_pages +=
                self.chunks_supplied.test_and_set_range(full_end_chunk, full_end_chunk + 1)
                    * trailing_pages;
        }
        if resupplied_pages > 0 {
            self.page_fault_counter.increment_refaults(resupplied_pages, Ordering::Relaxed);
        }
    }

    /// Handles the `VMO_ZERO_CHILDREN` signal from Zircon on the pager VMO.
    ///
    /// If `num_children` is 0, the `FileHolder` is downgraded from `Strong` to `Weak` to break the
    /// cyclic reference and allow the file resources to be cleaned up if unused. If a new child
    /// was created between the signal being emitted and us handling it, we re-register the
    /// watcher so it will trigger again.
    fn receive_signal_packet(&self, signals: zx::SignalPacket) {
        storage_trace::duration!("storage", "ErofsPager::signal_zero_children");
        assert!(signals.observed().contains(zx::Signals::VMO_ZERO_CHILDREN));

        let mut file_holder = self.file.lock().unwrap();
        let strong = match &*file_holder {
            FileHolder::Strong(strong) => strong.clone(),
            FileHolder::Weak(_) => return,
        };

        match strong.vmo().info() {
            Ok(info) => {
                if info.num_children == 0 {
                    let weak = FileHolder::Weak(Arc::downgrade(&strong));
                    *file_holder = weak;
                } else {
                    // Re-register the wait.
                    if let Err(e) = strong.register_zero_children_wait() {
                        log::error!("Failed to re-register VMO_ZERO_CHILDREN wait: {:?}", e);
                    }
                }
            }
            Err(e) => {
                log::error!("Failed to query VMO info: {:?}", e);
            }
        }
    }

    fn receive_pager_packet(&self, contents: zx::PagerPacket) {
        let command = contents.command();
        if command == ZX_PAGER_VMO_COMPLETE {
            storage_trace::duration!("storage", "ErofsPager::vmo_complete");
            return;
        }

        let range = contents.range();
        // If the command is anything except read, fail the request.
        if command != ZX_PAGER_VMO_READ {
            if let Ok(file) = self.get_file() {
                let _ = self.pager.op_range(
                    zx::PagerOp::Fail(zx::Status::NOT_SUPPORTED),
                    file.vmo(),
                    range,
                );
            }
            return;
        }

        if let Err(e) = self.page_in(range.clone()) {
            log::error!("Page fault handler failed: {:?}", e);
            if let Ok(file) = self.get_file() {
                let _ = self.pager.op_range(zx::PagerOp::Fail(e), file.vmo(), range);
            }
        }
    }
}

impl fasync::PacketReceiver for ErofsPacketReceiver {
    fn receive_packet(&self, packet: zx::Packet) {
        match packet.contents() {
            zx::PacketContents::Pager(contents) => {
                self.receive_pager_packet(contents);
            }
            zx::PacketContents::SignalOne(signals) => {
                self.receive_signal_packet(signals);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::volume::ErofsVolume;
    use erofs_serializer::{SerializerNode, serialize};

    #[fuchsia::test]
    async fn test_erofs_page_refault_tracking() {
        const FILE_SIZE: u64 = READAHEAD_ALIGNMENT * 4 - 4096;
        let image = serialize(&[SerializerNode::File {
            name: "multi_chunk".to_string(),
            data: vec![0xabu8; FILE_SIZE as usize],
        }]);
        let backing_vmo = zx::Vmo::create(image.len() as u64).unwrap();
        backing_vmo.write(&image, 0).unwrap();

        let pager = Arc::new(ErofsPager::new().unwrap());
        let ro_counter =
            PageFaultCounter::from_vmo_readonly(pager.page_fault_counter().readonly_vmo().unwrap())
                .unwrap();
        let volume = Arc::new(ErofsVolume::new(backing_vmo, pager.clone()).unwrap());
        let root_node = volume.fs().root_node();

        let file_node = match volume.fs().lookup(&root_node, "multi_chunk").unwrap().unwrap() {
            erofs::Node::File(node) => node,
            _ => panic!("expected file node"),
        };
        let file = ErofsFile::new(volume, file_node).unwrap();
        let pages_per_chunk = READAHEAD_ALIGNMENT / zx::system_get_page_size() as u64;

        // Nothing has been read yet.
        assert_eq!(ro_counter.read_refaults(Ordering::SeqCst), 0);
        assert_eq!(ro_counter.read_faults(Ordering::SeqCst), 0);

        // Initial page-in of chunk 0 via real kernel VMO page fault.
        let vmo1 = file.vmo().duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let data =
            fuchsia_async::unblock(move || vmo1.read_to_vec::<u8>(4096, 4096).unwrap()).await;
        assert_eq!(data, vec![0xabu8; 4096]);
        assert_eq!(ro_counter.read_refaults(Ordering::SeqCst), 0);
        assert_eq!(ro_counter.read_faults(Ordering::SeqCst), pages_per_chunk);

        // Initial page-in spanning chunks 2 and 3 via real kernel VMO page fault.
        let vmo2 = file.vmo().duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let data = fuchsia_async::unblock(move || {
            vmo2.read_to_vec::<u8>(READAHEAD_ALIGNMENT * 2 + 4096, READAHEAD_ALIGNMENT).unwrap()
        })
        .await;
        assert_eq!(data, vec![0xabu8; READAHEAD_ALIGNMENT as usize]);
        assert_eq!(ro_counter.read_refaults(Ordering::SeqCst), 0);
        assert_eq!(ro_counter.read_faults(Ordering::SeqCst), 3 * pages_per_chunk - 1);

        // Initial page-in of previously untouched chunk 1 via real kernel VMO page fault.
        let vmo3 = file.vmo().duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let data = fuchsia_async::unblock(move || {
            vmo3.read_to_vec::<u8>(READAHEAD_ALIGNMENT, 4096).unwrap()
        })
        .await;
        assert_eq!(data, vec![0xabu8; 4096]);
        assert_eq!(ro_counter.read_refaults(Ordering::SeqCst), 0);
        assert_eq!(ro_counter.read_faults(Ordering::SeqCst), 4 * pages_per_chunk - 1);

        // Simulate kernel eviction followed by re-supply of chunks 2 and 3 (one full chunk and the
        // last chunk which is one page short).
        let registrations = pager.registrations.lock().unwrap();
        let receiver = registrations.values().next().unwrap().receiver();
        receiver.page_in(FILE_SIZE - READAHEAD_ALIGNMENT..FILE_SIZE).unwrap();
        assert_eq!(ro_counter.read_refaults(Ordering::SeqCst), 2 * pages_per_chunk - 1);
        assert_eq!(ro_counter.read_faults(Ordering::SeqCst), 6 * pages_per_chunk - 2);
    }
}
