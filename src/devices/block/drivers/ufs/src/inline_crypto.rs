// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Per-LUN `fuchsia.hardware.inlineencryption/Device` server for UFS inline encryption.
//!
//! [`UfsInlineCryptoServer`] links client key requests to the
//! `fuchsia.hardware.inlineencryption/Controller` backend, UFSHCI `CRYPTOCFG` registers, and the
//! per-LUN `block_server` key registry.
//!
//! # Lifecycle
//!
//! 1. **Program key**: `Device::ProgramKey` acquires [`PowerControl::acquire_active`], calls
//!    `Controller::ProgramKeySlot`, writes `CRYPTOCFG` via [`PowerGuard::write_crypto_cfg`], and
//!    registers the hardware keyslot directly with the LUN's `block_server`. No global IO drain
//!    is needed because UFSHCI 4.0 section 7.1.3 step 3 only requires no pending transfer on the
//!    entry being updated, and no session is authorized for the new slot yet. Errors roll back
//!    before returning.
//! 2. **Encrypted IO**: Each LUN's `block_server` authorizes raw hardware keyslots per session
//!    under `Epoch::global().guard()`. `UfsBlockDevice` validates 64-bit Data Unit Number (DUN)
//!    wrap, and `TransferRequestProcessor` bounds-checks the slot before admission and checks the
//!    active bit under the request-list lock.
//! 3. **Connection close**: Closing `Device` calls `block_server.revoke_key_slots(&slots).await`
//!    without holding [`PowerControl`], synchronously revoking tokens and session authorizations
//!    and waiting for every request decoded before revocation to finish. It then acquires
//!    `Active`, removes each slot from [`crate::device_manager::DeviceManager::crypto_slots`],
//!    clears `CRYPTOCFG` via [`PowerGuard::clear_crypto_cfg`], and calls
//!    `Controller::EvictKeySlot` (dropping from `crypto_slots` and skipping eviction if waking
//!    fails).
//! 4. **Suspend, reset, and restore**: Inline encryption is only enabled when the backend
//!    advertises `supports_restore_keys == Some(true)`, so [`PowerGuard::suspend`] may enter
//!    [`crate::power::PowerState::PowerDown`] (clearing `active_crypto_slots`) while keys are
//!    active. `PowerGuard::reset_hardware` calls [`PowerGuard::restore_keys`] and
//!    [`PowerGuard::write_crypto_cfg`] for every entry in `crypto_slots` before client IO
//!    reopens; a slot whose connection closed during suspend is restored and then evicted once
//!    its eviction acquires `Active`. On failure, the controller stops (`HCE = 0`) with
//!    `needs_reset`.
//! 5. **Driver stop**: `UfsDriver::finalize_crypto_on_stop` drops `ControllerProxy` after
//!    `quiesce()` confirms `HCE == 0`, or leaks the channel on failure so eviction cannot race DMA.

use crate::UfsError;
use crate::block_device::LunBlockServer;
use crate::power::{PowerControl, PowerGuard, PowerHooks, PowerStep};
use fidl_fuchsia_hardware_inlineencryption as finlineencryption;
use futures::TryStreamExt;
use log::{error, warn};
use mmio::Mmio;
use std::fmt;
use std::sync::Arc;

impl<M: Mmio, H: PowerHooks> PowerGuard<'_, M, H> {
    /// Evicts hardware keyslot `slot` from the inline encryption backend.
    ///
    /// Maps `ZX_ERR_NOT_SUPPORTED` (return status or epitaph) to `Ok(())` with a warning.
    async fn evict_key_slot(
        &self,
        proxy: Option<&finlineencryption::ControllerProxy>,
        slot: u8,
    ) -> Result<(), UfsError> {
        let Some(proxy) = proxy else {
            return Ok(());
        };
        match self.run_power_step(PowerStep::EvictKeySlot, proxy.evict_key_slot(slot)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(raw)) if raw == zx::Status::NOT_SUPPORTED.into_raw() => {
                warn!(slot; "Inline encryption controller does not implement EvictKeySlot");
                Ok(())
            }
            Ok(Err(raw)) => {
                let status = zx::Status::err_from_raw(raw);
                error!(slot, status:%; "Inline encryption EvictKeySlot returned error");
                Err(UfsError::IoError)
            }
            Err(fidl::Error::ClientChannelClosed { epitaph, .. })
                if Result::<(), zx::Status>::from(&epitaph).err()
                    == Some(zx::Status::NOT_SUPPORTED) =>
            {
                warn!(slot; "Inline encryption controller closed channel on EvictKeySlot");
                Ok(())
            }
            Err(err) => {
                error!(slot, err:?; "Inline encryption EvictKeySlot FIDL call failed");
                Err(UfsError::IoError)
            }
        }
    }

    /// Calls `Controller::RestoreKeys` to restore active keys after a hardware reset.
    ///
    /// # Errors
    ///
    /// Returns [`UfsError::IoError`] if no `Controller` proxy is present or the FIDL call
    /// fails.
    pub async fn restore_keys(&self) -> Result<(), UfsError> {
        let Some(proxy) = self.inline_crypto.as_ref() else {
            error!("Cannot restore inline encryption keys without Controller proxy");
            return Err(UfsError::IoError);
        };
        match self.run_power_step(PowerStep::RestoreKeys, proxy.restore_keys()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(raw)) => {
                let status = zx::Status::err_from_raw(raw);
                error!(status:%; "Inline encryption RestoreKeys returned error");
                Err(UfsError::IoError)
            }
            Err(err) => {
                error!(err:?; "Inline encryption RestoreKeys FIDL call failed");
                Err(UfsError::IoError)
            }
        }
    }
}

/// LUN-scoped server for `fuchsia.hardware.inlineencryption/Device`.
pub struct UfsInlineCryptoServer<M: Mmio + Send + Sync + 'static, H: PowerHooks> {
    lun: u8,
    /// Registers and revokes raw hardware keyslot tokens for this LUN's block sessions.
    block_server: Arc<LunBlockServer<M>>,
    inline_crypto: finlineencryption::ControllerProxy,
    power: Arc<PowerControl<M, H>>,
}

impl<M: Mmio + Send + Sync + 'static, H: PowerHooks> fmt::Debug for UfsInlineCryptoServer<M, H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UfsInlineCryptoServer").field("lun", &self.lun).finish_non_exhaustive()
    }
}

impl<M: Mmio + Send + Sync + 'static, H: PowerHooks> UfsInlineCryptoServer<M, H> {
    pub fn new(
        lun: u8,
        block_server: Arc<LunBlockServer<M>>,
        inline_crypto: finlineencryption::ControllerProxy,
        power: Arc<PowerControl<M, H>>,
    ) -> Self {
        Self { lun, block_server, inline_crypto, power }
    }

    /// Clears `CRYPTOCFG[hw_slot]` and evicts `hw_slot` from the backend on `program_key`
    /// rollback or client eviction.
    async fn clear_and_evict_slot(&self, guard: &mut PowerGuard<'_, M, H>, hw_slot: u8) {
        if let Err(err) = guard.clear_crypto_cfg(hw_slot) {
            warn!(lun = self.lun, hw_slot, err:%; "Failed to clear CRYPTOCFG");
        }
        let _: Result<(), UfsError> =
            guard.evict_key_slot(Some(&self.inline_crypto), hw_slot).await;
    }

    async fn program_key(
        &self,
        wrapped_key: Vec<u8>,
        data_unit_size: u32,
        slots: &mut Vec<u8>,
    ) -> Result<zx::EventPair, zx::Status> {
        let controller = self.power.processor.controller();
        if !controller.is_crypto_enabled() {
            return Err(zx::Status::NOT_SUPPORTED);
        }
        if data_unit_size != self.block_server.session_manager().block_size() {
            return Err(zx::Status::INVALID_ARGS);
        }
        controller.validate_crypto_data_unit_size(data_unit_size).map_err(zx::Status::from)?;

        let mut guard = self.power.acquire_active().await.map_err(|_| zx::Status::BAD_STATE)?;
        let hw_slot = match guard
            .run_power_step(
                PowerStep::ProgramKeySlot,
                self.inline_crypto.program_key_slot(&wrapped_key, data_unit_size),
            )
            .await
        {
            Ok(Ok(slot)) => slot,
            Ok(Err(raw)) => return Err(zx::Status::err_from_raw(raw)),
            Err(err) => {
                error!(lun = self.lun, err:?; "ProgramKeySlot FIDL call failed");
                return Err(zx::Status::INTERNAL);
            }
        };

        if usize::from(hw_slot) >= controller.crypto_slot_count() {
            error!(
                lun = self.lun,
                hw_slot,
                slot_count = controller.crypto_slot_count();
                "Backend returned out-of-range hardware keyslot"
            );
            let _: Result<(), UfsError> =
                guard.evict_key_slot(Some(&self.inline_crypto), hw_slot).await;
            return Err(zx::Status::INTERNAL);
        }
        if guard.crypto_slots.contains_key(&hw_slot) {
            error!(lun = self.lun, hw_slot; "Refusing duplicate hardware keyslot from backend");
            return Err(zx::Status::BAD_STATE);
        }

        if let Err(status) =
            guard.write_crypto_cfg(hw_slot, data_unit_size).map_err(zx::Status::from)
        {
            let _: Result<(), UfsError> =
                guard.evict_key_slot(Some(&self.inline_crypto), hw_slot).await;
            return Err(status);
        }
        let key_token = match self.block_server.register_key_slot(hw_slot) {
            Ok(token) => token,
            Err(status) => {
                self.clear_and_evict_slot(&mut guard, hw_slot).await;
                return Err(status);
            }
        };

        guard.crypto_slots.insert(hw_slot, data_unit_size);
        slots.push(hw_slot);
        Ok(key_token)
    }

    async fn derive_raw_secret(&self, wrapped_key: Vec<u8>) -> Result<Vec<u8>, zx::Status> {
        // Hold a client transaction guard so the power task wakes the controller and keeps the
        // inline crypto engine powered across the RPC.
        let _tx_guard = self
            .power
            .processor
            .begin_client_transaction()
            .await
            .map_err(|_| zx::Status::BAD_STATE)?;
        match self.inline_crypto.derive_raw_secret(&wrapped_key).await {
            Ok(Ok(secret)) => Ok(secret),
            Ok(Err(raw)) => Err(zx::Status::err_from_raw(raw)),
            Err(err) => {
                error!(lun = self.lun, err:?; "DeriveRawSecret FIDL call failed");
                Err(zx::Status::INTERNAL)
            }
        }
    }

    /// Revokes `slots` from `block_server`, waits for in-flight requests to finish, clears
    /// `CRYPTOCFG`, and evicts each hardware keyslot when a `Device` connection closes.
    ///
    /// Awaits `block_server.revoke_key_slots` without holding [`PowerControl`] because requests
    /// parked on admission hold `block_server` epoch guards; locking `PowerControl` first would
    /// deadlock resume. Always removes `slots` from `DeviceManager::crypto_slots`, skipping
    /// `EvictKeySlot` if waking fails.
    async fn evict_client_slots(&self, mut slots: Vec<u8>) {
        if slots.is_empty() {
            return;
        }
        slots.sort_unstable();
        slots.dedup();

        // Synchronously revokes key tokens and session authorizations, then waits until every
        // request decoded before revocation completes.
        self.block_server.revoke_key_slots(&slots).await;

        if let Ok(mut guard) = self.power.acquire_active().await {
            for hw_slot in slots {
                guard.crypto_slots.remove(&hw_slot);
                self.clear_and_evict_slot(&mut guard, hw_slot).await;
            }
        } else {
            let mut guard = self.power.lock().await;
            for hw_slot in slots {
                guard.crypto_slots.remove(&hw_slot);
            }
        }
    }

    /// Serves all requests on `stream` and evicts every keyslot programmed on this connection when
    /// the client closes the channel.
    pub async fn serve(self: Arc<Self>, mut stream: finlineencryption::DeviceRequestStream) {
        let mut slots = Vec::new();
        loop {
            match stream.try_next().await {
                Ok(Some(finlineencryption::DeviceRequest::ProgramKey {
                    wrapped_key,
                    data_unit_size,
                    responder,
                })) => {
                    let res = self
                        .program_key(wrapped_key, data_unit_size, &mut slots)
                        .await
                        .map_err(zx::Status::into_raw);
                    if responder.send(res).is_err() {
                        break;
                    }
                }
                Ok(Some(finlineencryption::DeviceRequest::DeriveRawSecret {
                    wrapped_key,
                    responder,
                })) => {
                    let res = self.derive_raw_secret(wrapped_key).await;
                    if responder.send(res.as_deref().map_err(|s| s.into_raw())).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    warn!(lun = self.lun, err:?; "Inline encryption Device stream error");
                    break;
                }
            }
        }
        self.evict_client_slots(slots).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_device::{BlockServerCompleter, UfsBlockDevice};
    use crate::constants::{
        CRYPTO_CFG_DW16_OFFSET, CRYPTO_CFG_STRIDE, DEFAULT_CRYPTO_CFG_OFFSET,
        POWER_STEP_STALL_REPEAT, POWER_STEP_STALL_WARN,
    };
    use crate::descriptors::UnitDescriptor;
    use crate::device_manager::DeviceManager;
    use crate::power::{DevicePowerState, POWER_STEP_IDLE, PowerState};
    use crate::power_worker::{PowerWorker, PowerWorkerParams};
    use crate::quirks::HostQuirks;
    use crate::registers::{
        AutoHibernateIdleTimerReg, CapabilityReg, HostControllerEnableReg, HostControllerStatusReg,
        PowerModeStatus, UicCommandReg, UtrListRunStopReg,
    };
    use crate::request_list::InlineCryptoConfig;
    use crate::scsi::{ScsiOpcode, StartStopPowerCondition};
    use crate::testing::fake_ufs::{
        CAP_AUTO_HIBERNATE_SUPPORT, FakeMmio, HCS_ACTIVE_LINK, hcs_power_mode_status, map_vmo,
        uic_hardware, wait_until,
    };
    use crate::testing::{
        MMIO_SIZE, OCS_SUCCESS, PAGE_SIZE, TestProcessor, answer_reinit_through_tur,
        answer_runtime_sleep_entry, answer_sleep_resume, answer_system_suspend,
        complete_power_down_reinit, create_test_processor, fake_phy, fake_utp, io_callback,
        scsi_response, wait_async, wait_for_any_doorbell,
    };
    use crate::transfer_request_processor::DataTransfer;
    use crate::{Bus, PlatformPower};
    use block_protocol::{BlockFifoCommand, BlockFifoRequest, BlockFifoResponse};
    use fidl::endpoints::{create_proxy, create_proxy_and_stream};
    use fidl_fuchsia_hardware_ufs_phy as fufs_phy;
    use fidl_fuchsia_storage_block as fblock;
    use fidl_fuchsia_storage_block::DeviceFlag;
    use fuchsia_async as fasync;
    use fuchsia_inspect as inspect;
    use fuchsia_inspect::reader::{DiagnosticsHierarchy, Property};
    use fuchsia_sync::Mutex;
    use futures::poll;
    use mmio::{ReadableRegister, Register, WritableRegister};
    use std::collections::BTreeSet;
    use std::pin::pin;
    use std::sync::Barrier;
    use std::sync::atomic::Ordering;
    use std::task::Poll;
    use std::thread;
    use zerocopy::IntoBytes;
    use zerocopy::byteorder::big_endian::U64;

    #[derive(Default)]
    struct FakeControllerBackend {
        next_slot: u8,
        active_slots: BTreeSet<u8>,
        program_calls: Vec<(Vec<u8>, u32, u8)>,
        derive_calls: Vec<Vec<u8>>,
        evicted_slots: Vec<u8>,
        power_steps: Vec<String>,
        fail_evict: bool,
        restore_calls: usize,
        fail_restore_attempts: usize,
        restored_slots: Vec<Vec<u8>>,
    }

    fn spawn_fake_inline_crypto(
        state: Arc<Mutex<FakeControllerBackend>>,
        inspector: inspect::Inspector,
    ) -> (finlineencryption::ControllerProxy, fasync::Task<()>) {
        let (proxy, mut stream) = create_proxy_and_stream::<finlineencryption::ControllerMarker>();
        let task = fasync::Task::spawn(async move {
            while let Some(req) = stream.try_next().await.unwrap() {
                match req {
                    finlineencryption::ControllerRequest::GetProperties { responder } => {
                        responder
                            .send(&finlineencryption::ControllerProperties {
                                supports_restore_keys: Some(true),
                                ..Default::default()
                            })
                            .unwrap();
                    }
                    finlineencryption::ControllerRequest::ProgramKeySlot {
                        wrapped_key,
                        data_unit_size,
                        responder,
                    } => {
                        let step = read_power_step(&inspector).await;
                        let mut st = state.lock();
                        st.power_steps.push(step);
                        if wrapped_key.len() < 32 {
                            responder.send(Err(zx::Status::INVALID_ARGS.into_raw())).unwrap();
                            continue;
                        }
                        let slot = st.next_slot;
                        st.next_slot = st.next_slot.wrapping_add(1);
                        st.active_slots.insert(slot);
                        st.program_calls.push((wrapped_key, data_unit_size, slot));
                        responder.send(Ok(slot)).unwrap();
                    }
                    finlineencryption::ControllerRequest::DeriveRawSecret {
                        wrapped_key,
                        responder,
                    } => {
                        if wrapped_key.len() < 32 {
                            responder.send(Err(zx::Status::INVALID_ARGS.into_raw())).unwrap();
                            continue;
                        }
                        state.lock().derive_calls.push(wrapped_key.clone());
                        let mut secret = vec![0xA5u8; 32];
                        secret[0] = wrapped_key[0];
                        responder.send(Ok(&secret)).unwrap();
                    }
                    finlineencryption::ControllerRequest::EvictKeySlot { slot, responder } => {
                        let step = read_power_step(&inspector).await;
                        let mut st = state.lock();
                        st.power_steps.push(step);
                        if st.fail_evict {
                            responder.send(Err(zx::Status::IO.into_raw())).unwrap();
                        } else {
                            st.active_slots.remove(&slot);
                            st.evicted_slots.push(slot);
                            responder.send(Ok(())).unwrap();
                        }
                    }
                    finlineencryption::ControllerRequest::RestoreKeys { responder } => {
                        let step = read_power_step(&inspector).await;
                        let mut st = state.lock();
                        st.power_steps.push(step);
                        st.restore_calls += 1;
                        if st.fail_restore_attempts > 0 {
                            st.fail_restore_attempts -= 1;
                            responder.send(Err(zx::Status::IO.into_raw())).unwrap();
                        } else {
                            let snapshot = st.active_slots.iter().copied().collect();
                            st.restored_slots.push(snapshot);
                            responder.send(Ok(())).unwrap();
                        }
                    }
                }
            }
        });
        (proxy, task)
    }

    fn make_lun_server(lun: u8, processor: &Arc<TestProcessor>) -> Arc<LunBlockServer<FakeMmio>> {
        let unit = UnitDescriptor { logical_block_count: U64::new(64), ..Default::default() };
        UfsBlockDevice::new(lun, 4096, &unit, DeviceFlag::FUA_SUPPORT, Arc::clone(processor))
            .into_server()
    }

    struct BlockSessionHandle {
        block_proxy: fblock::BlockProxy,
        session: fblock::SessionProxy,
        fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest>,
        vmoid: u16,
        server_task: fasync::Task<()>,
    }

    impl BlockSessionHandle {
        async fn open(server: &Arc<LunBlockServer<FakeMmio>>) -> Self {
            let (block_proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
            let server_clone = Arc::clone(server);
            let server_task = fasync::Task::local(async move {
                let _ = server_clone.handle_requests(stream).await;
            });
            let (session, session_server) = create_proxy::<fblock::SessionMarker>();
            block_proxy.open_session(session_server).unwrap();
            let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
                session.get_fifo().await.unwrap().unwrap().into();
            let vmo = zx::Vmo::create(PAGE_SIZE).unwrap();
            let vmo_id = session
                .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
                .await
                .unwrap()
                .unwrap();
            Self { block_proxy, session, fifo, vmoid: vmo_id.id, server_task }
        }

        fn send_encrypted_write(&self, reqid: u32, slot: u8, dun: u64) {
            let req = BlockFifoRequest {
                command: BlockFifoCommand {
                    opcode: fblock::BlockOpcode::Write.into_primitive(),
                    flags: fblock::BlockIoFlag::INLINE_ENCRYPTION_ENABLED.bits(),
                    ..Default::default()
                },
                reqid,
                vmoid: self.vmoid,
                length: 1,
                vmo_offset: 0,
                dev_offset: 0,
                slot,
                dun,
                ..Default::default()
            };
            self.fifo.write(&[req]).unwrap();
        }

        async fn recv_response(&self) -> BlockFifoResponse {
            fasync::OnSignals::new(&self.fifo, zx::Signals::FIFO_READABLE).await.unwrap();
            let mut resp = [BlockFifoResponse::default()];
            assert_eq!(self.fifo.read(&mut resp).unwrap().get(), 1);
            resp[0]
        }

        async fn close(self) {
            drop(self.fifo);
            drop(self.session);
            drop(self.block_proxy);
            self.server_task.await;
        }
    }

    struct CryptoTestHarness {
        mmio_vmo: zx::Vmo,
        processor: Arc<TestProcessor>,
        backend_state: Arc<Mutex<FakeControllerBackend>>,
        ctrl_task: fasync::Task<()>,
        scope: fasync::Scope,
        power: Arc<PowerControl<FakeMmio, PlatformPower<FakeMmio>>>,
        lun0_server: Arc<LunBlockServer<FakeMmio>>,
        server: Arc<UfsInlineCryptoServer<FakeMmio, PlatformPower<FakeMmio>>>,
    }

    impl CryptoTestHarness {
        fn new(next_slot: u8) -> Self {
            Self::with_phy(next_slot, None)
        }

        fn with_phy(next_slot: u8, phy_proxy: Option<fufs_phy::UfsPhyProxy>) -> Self {
            let (mmio_vmo, processor) = create_test_processor();
            assert_eq!(processor.controller().enable_inline_crypto(), 64);
            let backend_state =
                Arc::new(Mutex::new(FakeControllerBackend { next_slot, ..Default::default() }));
            let inspector = inspect::Inspector::default();
            let ufs_node = inspector.root().create_child("ufs");
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.init_inspect(&ufs_node);
            inspector.root().record(ufs_node);
            let (ctrl_proxy, ctrl_task) =
                spawn_fake_inline_crypto(Arc::clone(&backend_state), inspector);
            let scope = fasync::Scope::new();
            let hooks = PlatformPower::new(
                Arc::clone(processor.controller()),
                Bus::Pdev { interconnect_path: None },
                phy_proxy.clone(),
                scope.to_handle(),
            );
            mgr.inline_crypto = Some(ctrl_proxy.clone());
            let power = Arc::new(PowerControl::new(mgr, Arc::clone(&processor), phy_proxy, hooks));
            let lun0_server = make_lun_server(0, &processor);
            let server = Arc::new(UfsInlineCryptoServer::new(
                0,
                Arc::clone(&lun0_server),
                ctrl_proxy,
                Arc::clone(&power),
            ));
            Self {
                mmio_vmo,
                processor,
                backend_state,
                ctrl_task,
                scope,
                power,
                lun0_server,
                server,
            }
        }

        fn connect(&self) -> (finlineencryption::DeviceProxy, fasync::Task<()>) {
            let (proxy, stream) = create_proxy_and_stream::<finlineencryption::DeviceMarker>();
            let task = fasync::Task::spawn(Arc::clone(&self.server).serve(stream));
            (proxy, task)
        }

        async fn shutdown(self) {
            let Self { scope, server, power, ctrl_task, .. } = self;
            drop(server);
            drop(power);
            scope.cancel().await;
            ctrl_task.await;
        }
    }

    async fn read_power_step(inspector: &inspect::Inspector) -> String {
        let hierarchy: DiagnosticsHierarchy =
            inspect::reader::read(inspector).await.expect("inspect::reader::read failed");
        hierarchy
            .get_property_by_path(&["ufs", "power_step"])
            .and_then(Property::string)
            .expect("missing root/ufs/power_step")
            .to_string()
    }

    fn power_step_inspect(
        exec: &mut fasync::TestExecutor,
        inspector: &inspect::Inspector,
    ) -> String {
        let Poll::Ready(step) = exec.run_until_stalled(&mut pin!(read_power_step(inspector)))
        else {
            panic!("inspect::reader::read stalled");
        };
        step
    }

    #[fuchsia::test]
    async fn test_program_key_derive_secret_and_evict_after_inflight_barrier() {
        let h = CryptoTestHarness::new(5);
        h.processor.set_io_completer(Arc::new(BlockServerCompleter::new([(0u8, &h.lun0_server)])));
        let regs = FakeMmio::new(&h.mmio_vmo, MMIO_SIZE);
        let mut utp = fake_utp(&h.mmio_vmo, &h.processor);
        let (dev_proxy, serve_task) = h.connect();

        // Invalid data_unit_size (512 != LUN block_size 4096) is rejected before calling backend.
        let key_blob = vec![0x42u8; 64];
        assert_eq!(
            dev_proxy.program_key(&key_blob, 512).await.unwrap().unwrap_err(),
            zx::Status::INVALID_ARGS.into_raw()
        );
        assert!(h.backend_state.lock().program_calls.is_empty());

        // Valid ProgramKey installs hw_slot 5, writes CRYPTOCFG[5] DW16 (`0x8000_0008`), and
        // returns an EventPair token registered directly against hw_slot 5 on `lun0_server`.
        let key_token = dev_proxy.program_key(&key_blob, 4096).await.unwrap().unwrap();
        let token_for_reg = key_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let token_after_close = key_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        assert!(h.processor.controller().is_crypto_slot_configured(5));
        let cfg5_offset =
            DEFAULT_CRYPTO_CFG_OFFSET + 5 * CRYPTO_CFG_STRIDE + CRYPTO_CFG_DW16_OFFSET;
        assert_eq!(regs.load32(cfg5_offset), 0x8000_0008);
        assert!(h.power.lock().await.crypto_slots.contains_key(&5));

        // DeriveRawSecret forwards to backend and returns 32-byte secret.
        let secret = dev_proxy.derive_raw_secret(&key_blob).await.unwrap().unwrap();
        assert_eq!(secret.len(), 32);
        assert_eq!(secret[0], 0x42);

        // Register the token on a real `fuchsia.storage.block` session on LUN 0 and run an
        // encrypted write: the UTRD carries `CE = 1` and `CCI = hw_slot` (5).
        let session = BlockSessionHandle::open(&h.lun0_server).await;
        let registered_slot = session.session.register_key(token_for_reg).await.unwrap().unwrap();
        assert_eq!(registered_slot, 5);

        session.send_encrypted_write(1, registered_slot, 0x99);
        let slot = wait_for_any_doorbell(&utp);
        let utrd = utp.utrd(slot);
        assert!(utrd.crypto_enabled());
        assert_eq!(utrd.crypto_config_index(), 5);
        assert_eq!(utrd.data_unit_number(), 0x99);
        utp.complete(slot, scsi_response(slot, 0).as_bytes(), OCS_SUCCESS);
        let resp = session.recv_response().await;
        assert_eq!((resp.reqid, resp.status), (1, zx::sys::ZX_OK));

        // Start a second encrypted write and leave it in flight when closing `Device`.
        session.send_encrypted_write(2, registered_slot, 0xAA);
        let inflight_slot = wait_for_any_doorbell(&utp);

        drop(dev_proxy);

        // Token peer closes immediately via `block_server.revoke_key_slots`.
        fasync::OnSignals::new(&key_token, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();

        // Registering a duplicate of the revoked token fails with `ACCESS_DENIED`.
        assert_eq!(
            session.session.register_key(token_after_close).await.unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );

        // A new encrypted request on the already-authorized session fails with `ACCESS_DENIED`.
        session.send_encrypted_write(3, registered_slot, 0xBB);
        let denied_resp = session.recv_response().await;
        assert_eq!(
            (denied_resp.reqid, denied_resp.status),
            (3, zx::Status::ACCESS_DENIED.into_raw())
        );

        // While the in-flight write still holds its epoch guard, `CRYPTOCFG[5]` stays enabled
        // and the backend has not seen `EvictKeySlot(5)`.
        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(10)))
            .await;
        assert!(h.processor.controller().is_crypto_slot_configured(5));
        assert_eq!(regs.load32(cfg5_offset), 0x8000_0008);
        assert!(h.backend_state.lock().evicted_slots.is_empty());

        // Completing the in-flight write releases the epoch barrier; eviction then clears
        // `CRYPTOCFG[5]` and calls `EvictKeySlot(5)`.
        utp.complete(inflight_slot, scsi_response(inflight_slot, 0).as_bytes(), OCS_SUCCESS);
        let ok_resp = session.recv_response().await;
        assert_eq!((ok_resp.reqid, ok_resp.status), (2, zx::sys::ZX_OK));

        serve_task.await;
        assert!(!h.processor.controller().is_crypto_slot_configured(5));
        assert_eq!(regs.load32(cfg5_offset), 0);
        {
            let backend = h.backend_state.lock();
            assert_eq!(backend.evicted_slots, vec![5]);
            assert_eq!(backend.power_steps, vec!["program_key_slot", "evict_key_slot"]);
        }
        assert!(!h.power.lock().await.crypto_slots.contains_key(&5));

        session.close().await;
        h.shutdown().await;
    }

    #[fuchsia::test]
    async fn test_cross_lun_key_token_rejected_with_access_denied() {
        let h = CryptoTestHarness::new(2);
        let lun1_server = make_lun_server(1, &h.processor);
        h.processor.set_io_completer(Arc::new(BlockServerCompleter::new([
            (0u8, &h.lun0_server),
            (1u8, &lun1_server),
        ])));
        let (dev_proxy, serve_task) = h.connect();

        let key_token = dev_proxy.program_key(&[0x11u8; 64], 4096).await.unwrap().unwrap();
        let lun1_token = key_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

        // A token minted on LUN 0 is rejected by a session on LUN 1 with `ACCESS_DENIED`, and
        // LUN 1 rejects encrypted IO targeting raw hw_slot 2.
        let lun1_session = BlockSessionHandle::open(&lun1_server).await;
        assert_eq!(
            lun1_session.session.register_key(lun1_token).await.unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );
        lun1_session.send_encrypted_write(1, 2, 0x22);
        let resp = lun1_session.recv_response().await;
        assert_eq!((resp.reqid, resp.status), (1, zx::Status::ACCESS_DENIED.into_raw()));

        // The same token registers cleanly on LUN 0 and returns raw hw_slot 2.
        let lun0_session = BlockSessionHandle::open(&h.lun0_server).await;
        assert_eq!(lun0_session.session.register_key(key_token).await.unwrap(), Ok(2));

        lun1_session.close().await;
        lun0_session.close().await;
        drop(dev_proxy);
        serve_task.await;
        assert_eq!(h.backend_state.lock().evicted_slots, vec![2]);
        h.shutdown().await;
    }

    #[fuchsia::test]
    async fn test_program_key_and_derive_secret_wake_runtime_sleep() {
        let h = CryptoTestHarness::new(0);
        let mut utp = fake_utp(&h.mmio_vmo, &h.processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let mut uic_regs = uic_hardware(&h.mmio_vmo, hcs);

        let hardware = thread::spawn(move || {
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            answer_sleep_resume(&mut utp, &mut uic_regs);
        });

        {
            let mut guard = h.power.lock().await;
            assert_eq!(guard.enter_runtime_sleep().await, Ok(()));
            assert_eq!(guard.power().mode, PowerState::RuntimeSleep);
        }
        let worker = PowerWorker::spawn(
            &h.scope,
            PowerWorkerParams {
                power: Arc::clone(&h.power),
                link_idle_timeout: zx::MonotonicDuration::from_seconds(60),
                runtime_sleep_timeout: zx::MonotonicDuration::from_seconds(60),
            },
        );

        let (dev_proxy, serve_task) = h.connect();
        let _token = dev_proxy.program_key(&[0x55u8; 64], 4096).await.unwrap().unwrap();
        assert_eq!(h.power.lock().await.power().mode, PowerState::Active);
        assert_eq!(dev_proxy.derive_raw_secret(&[0x77u8; 64]).await.unwrap().unwrap()[0], 0x77);

        drop(dev_proxy);
        serve_task.await;
        worker.shutdown().await;
        hardware.join().unwrap();
        h.shutdown().await;
    }

    #[fuchsia::test]
    async fn test_system_sleep_queues_requests_and_evicts_on_resume() {
        let h = CryptoTestHarness::new(9);
        let mut utp = fake_utp(&h.mmio_vmo, &h.processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let mut uic_regs = uic_hardware(&h.mmio_vmo, hcs);

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
            answer_sleep_resume(&mut utp, &mut uic_regs);
        });

        let (conn1_proxy, conn1_task) = h.connect();
        let token1 = conn1_proxy.program_key(&[0xAAu8; 64], 4096).await.unwrap().unwrap();
        assert!(h.processor.controller().is_crypto_slot_configured(9));

        // Enter SystemSleep.
        {
            let mut guard = h.power.lock().await;
            assert_eq!(guard.suspend().await, Ok(()));
            assert_eq!(guard.power().mode, PowerState::SystemSleep);
        }

        // Dropping `conn1_proxy` during SystemSleep revokes `token1` immediately and parks
        // eviction on client IO admission until system resume.
        drop(conn1_proxy);
        fasync::OnSignals::new(&token1, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
        let (conn2_proxy, conn2_task) = h.connect();
        let derive_fut =
            fasync::Task::local(async move { conn2_proxy.derive_raw_secret(&[0xBBu8; 64]).await });
        assert!(wait_async(|| h.processor.requests().blocked_on_admission() == 2).await);
        assert!(h.backend_state.lock().evicted_slots.is_empty());
        assert!(!h.processor.requests().needs_wake());

        // Resume opens admission, letting `conn1`'s eviction and `conn2`'s derive finish.
        h.power.lock().await.resume().await;
        conn1_task.await;
        assert_eq!(h.backend_state.lock().evicted_slots, vec![9]);
        assert!(!h.processor.controller().is_crypto_slot_configured(9));
        let secret = derive_fut.await.unwrap().unwrap();
        assert_eq!(secret[0], 0xBB);
        conn2_task.await;

        hardware.join().unwrap();
        h.shutdown().await;
    }

    #[fuchsia::test]
    async fn test_program_key_and_evict_while_link_parked_in_ah8_do_not_issue_uic() {
        let h = CryptoTestHarness::new(11);
        let mut regs = FakeMmio::new(&h.mmio_vmo, MMIO_SIZE);
        let mut hce = HostControllerEnableReg::from_raw(0);
        hce.set_host_controller_enable(true);
        hce.write(&mut regs);
        regs.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        let mut run_stop = UtrListRunStopReg::from_raw(0);
        run_stop.set_value(true);
        run_stop.write(&mut regs);
        // Simulate link parked in autonomous AH8 (`HCS.DP == 0`, `UCRDY == 1`) while controller
        // remains in `PowerState::Active`.
        regs.store32(HostControllerStatusReg::OFFSET, 1 << 3);

        h.processor.controller().configure_auto_hibernate(2000);
        {
            let guard = h.power.lock().await;
            assert!(guard.is_link_in_auto_hibernate());
        }
        let initial_ahit = AutoHibernateIdleTimerReg::read(&regs).0;
        assert_ne!(initial_ahit, 0);

        let (dev_proxy, serve_task) = h.connect();
        let _token = dev_proxy.program_key(&[0xCCu8; 64], 4096).await.unwrap().unwrap();
        assert!(h.processor.controller().is_crypto_slot_configured(11));
        assert_eq!(
            regs.load32(
                DEFAULT_CRYPTO_CFG_OFFSET + 11 * CRYPTO_CFG_STRIDE + CRYPTO_CFG_DW16_OFFSET
            ),
            0x8000_0008
        );
        // Neither `UICCMD` nor `AHIT` is disturbed when programming or evicting `CRYPTOCFG` while
        // the link is parked in autonomous AH8.
        assert_eq!(UicCommandReg::read(&regs).command_opcode(), 0);
        assert_eq!(AutoHibernateIdleTimerReg::read(&regs).0, initial_ahit);

        drop(dev_proxy);
        serve_task.await;
        assert!(!h.processor.controller().is_crypto_slot_configured(11));
        assert_eq!(h.backend_state.lock().evicted_slots, vec![11]);
        assert_eq!(UicCommandReg::read(&regs).command_opcode(), 0);
        assert_eq!(AutoHibernateIdleTimerReg::read(&regs).0, initial_ahit);

        h.shutdown().await;
    }

    #[fuchsia::test]
    async fn test_program_key_contended_on_power_control_does_not_block_suspend() {
        let h = CryptoTestHarness::new(7);
        let (conn1_proxy, conn1_task) = h.connect();
        let _token1 = conn1_proxy.program_key(&[0x77u8; 64], 4096).await.unwrap().unwrap();
        assert!(h.processor.controller().is_crypto_slot_configured(7));

        // Hold `PowerControl` while client IO is open (`PowerState::Active`), then issue a
        // concurrent `ProgramKey` on a second connection so it parks on `PowerControl::lock()`.
        let guard_hold = h.power.lock().await;
        let (conn2_proxy, conn2_task) = h.connect();
        let mut prog_fut = pin!(conn2_proxy.program_key(&[0x88u8; 64], 4096));
        assert!(poll!(&mut prog_fut).is_pending());
        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(5)))
            .await;
        assert!(poll!(&mut prog_fut).is_pending());

        // Suspend drains in-flight requests + client transactions while holding `PowerControl`, so
        // a contended `ProgramKey` waiting on `PowerControl::lock()` must not hold a client
        // transaction guard.
        assert_eq!(
            h.processor.drain_inflight(zx::MonotonicDuration::from_millis(20)).await,
            Ok(())
        );
        drop(guard_hold);

        let token2 = prog_fut.await.unwrap().unwrap();
        assert!(token2.basic_info().is_ok());
        assert!(h.processor.controller().is_crypto_slot_configured(8));

        drop(conn1_proxy);
        drop(conn2_proxy);
        conn1_task.await;
        conn2_task.await;
        assert_eq!(h.backend_state.lock().evicted_slots, vec![7, 8]);
        assert!(!h.power.lock().await.crypto_slots.contains_key(&7));

        h.shutdown().await;
    }

    #[fuchsia::test]
    fn test_hung_backend_call_reports_power_step_without_timeout() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let t0 = fasync::MonotonicInstant::from_zx(zx::MonotonicInstant::get());
        exec.set_fake_time(t0);

        let (_mmio_vmo, processor) = create_test_processor();
        assert_eq!(processor.controller().enable_inline_crypto(), 64);
        let (proxy, mut stream) = create_proxy_and_stream::<finlineencryption::ControllerMarker>();

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let warnings = Arc::clone(&mgr.power_step_stall_warning_count);
        let power = Arc::new(PowerControl::new(mgr, Arc::clone(&processor), None, ()));

        let lun0_server = make_lun_server(0, &processor);
        let server = UfsInlineCryptoServer::new(0, lun0_server, proxy, power);
        let mut slots = Vec::new();
        let res = {
            let mut prog = pin!(server.program_key(vec![0xAB; 64], 4096, &mut slots));
            assert!(exec.run_until_stalled(&mut prog).is_pending());

            // Receive `ProgramKeySlot` on the fake backend and hold the responder without replying.
            let responder = match exec.run_until_stalled(&mut pin!(stream.try_next())) {
                Poll::Ready(Ok(Some(finlineencryption::ControllerRequest::ProgramKeySlot {
                    responder,
                    ..
                }))) => responder,
                other => panic!("Unexpected Controller request: {other:?}"),
            };
            assert_eq!(power_step_inspect(&mut exec, &inspector), "program_key_slot");
            assert_eq!(warnings.load(Ordering::Acquire), 0);

            // Exceeding `POWER_STEP_STALL_WARN` and `POWER_STEP_STALL_REPEAT` emits warnings
            // without timing out or panicking.
            exec.set_fake_time(t0 + POWER_STEP_STALL_WARN.into());
            assert!(exec.wake_expired_timers());
            assert!(exec.run_until_stalled(&mut prog).is_pending());
            assert_eq!(warnings.load(Ordering::Acquire), 1);

            exec.set_fake_time(t0 + (POWER_STEP_STALL_WARN + POWER_STEP_STALL_REPEAT).into());
            assert!(exec.wake_expired_timers());
            assert!(exec.run_until_stalled(&mut prog).is_pending());
            assert_eq!(warnings.load(Ordering::Acquire), 2);
            assert_eq!(power_step_inspect(&mut exec, &inspector), "program_key_slot");

            // Answering the backend completes `program_key` cleanly and resets Inspect
            // `power_step`.
            responder.send(Ok(4)).unwrap();
            match exec.run_until_stalled(&mut prog) {
                Poll::Ready(res) => res,
                Poll::Pending => panic!("program_key stayed pending after backend response"),
            }
        };
        assert!(res.is_ok());
        assert_eq!(slots, vec![4]);
        assert!(processor.controller().is_crypto_slot_configured(4));
        assert_eq!(power_step_inspect(&mut exec, &inspector), POWER_STEP_IDLE);
    }

    #[fuchsia::test]
    async fn test_power_down_restore_crypto_keys_and_retry_resume_until_active() {
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let h = CryptoTestHarness::with_phy(4, Some(phy_proxy.clone()));
        h.processor.set_io_completer(Arc::new(BlockServerCompleter::new([(0u8, &h.lun0_server)])));
        let phy_mmio = h.mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let phy_task = fasync::Task::local(async move {
            while let Some(req) = phy_stream.try_next().await.unwrap() {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { responder, .. } => {
                        responder.send(Ok(())).unwrap();
                    }
                    fufs_phy::UfsPhyRequest::Init { responder, .. } => {
                        // Simulate `UfsPhy::Init` power-cycling the controller domain and leaving
                        // `HCE = 1, CGEN = 0`.
                        map_vmo(&phy_mmio, MMIO_SIZE).store32(HostControllerEnableReg::OFFSET, 1);
                        responder.send(Ok(())).unwrap();
                    }
                    fufs_phy::UfsPhyRequest::PrePowerModeChange { responder } => {
                        responder.send(Ok(())).unwrap();
                    }
                    other => panic!("Unexpected UfsPhy request: {other:?}"),
                }
            }
        });
        h.processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 0x3);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        let mut utp = fake_utp(&h.mmio_vmo, &h.processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_ACTIVE_LINK;
        let mut uic_regs = uic_hardware(&h.mmio_vmo, hcs);

        h.power.lock().await.power_down_supported = true;

        let (dev1_proxy, serve1) = h.connect();
        let (dev2_proxy, serve2) = h.connect();

        let token1 = dev1_proxy.program_key(&[0x11u8; 64], 4096).await.unwrap().unwrap();
        let token2 = dev2_proxy.program_key(&[0x22u8; 64], 4096).await.unwrap().unwrap();
        let token2_watch = token2.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

        let session = BlockSessionHandle::open(&h.lun0_server).await;
        assert_eq!(session.session.register_key(token1).await.unwrap(), Ok(4));
        assert_eq!(session.session.register_key(token2).await.unwrap(), Ok(5));

        let mmio_for_hw = h.mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let hardware = thread::spawn(move || {
            let mut hw_regs = FakeMmio::new(&mmio_for_hw, MMIO_SIZE);
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            // Simulate cold UFSHCI SRAM loss across `PowerDown`: zero `CRYPTOCFG[4]` & `[5]`.
            for s in [4usize, 5usize] {
                hw_regs.store32(
                    DEFAULT_CRYPTO_CFG_OFFSET + s * CRYPTO_CFG_STRIDE + CRYPTO_CFG_DW16_OFFSET,
                    0,
                );
            }
            // Fail the first resume attempt at `RestoreKeys` (which runs after `TUR`), then
            // succeed completely on the second resume attempt.
            answer_reinit_through_tur(&mut utp, &mut uic_regs);
            complete_power_down_reinit(&mut utp, &mut uic_regs);

            // Answer the gated encrypted block WRITE once `PowerState::Active` is restored.
            let slot = wait_for_any_doorbell(&utp);
            let utrd = utp.utrd(slot);
            assert!(utrd.crypto_enabled());
            assert_eq!(utrd.crypto_config_index(), 4);
            assert_eq!(utrd.data_unit_number(), 0x77);
            utp.complete(slot, scsi_response(slot, 0).as_bytes(), OCS_SUCCESS);
        });

        {
            let mut guard = h.power.lock().await;
            assert_eq!(guard.suspend().await, Ok(()));
            assert_eq!(guard.power().mode, PowerState::PowerDown);
        }

        // Close connection 2 while powered down: `block_server` revokes slot 5 immediately while
        // eviction stays parked on `acquire_active()`, leaving slot 5 in `crypto_slots` until
        // after resume restores it.
        drop(dev2_proxy);
        fasync::OnSignals::new(&token2_watch, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
        session.send_encrypted_write(1, 5, 0x55);
        let denied = session.recv_response().await;
        assert_eq!((denied.reqid, denied.status), (1, zx::Status::ACCESS_DENIED.into_raw()));
        assert!(wait_async(|| h.processor.requests().blocked_on_admission() == 1).await);
        assert!(h.power.lock().await.crypto_slots.contains_key(&5));

        // Fail the first `RestoreKeys` call to test retry recovery, and queue an encrypted write
        // on slot 4 while powered down.
        h.backend_state.lock().fail_restore_attempts = 1;
        session.send_encrypted_write(2, 4, 0x77);
        assert!(wait_async(|| h.processor.requests().blocked_on_admission() == 2).await);

        {
            let mut guard = h.power.lock().await;
            guard.resume().await;
            assert_eq!(guard.power(), DevicePowerState::ACTIVE);
            // While `guard` is still held, connection 2's parked eviction cannot acquire
            // `PowerControl` yet: both slots 4 and 5 are restored before slot 5 is evicted.
            let check_regs = FakeMmio::new(&h.mmio_vmo, MMIO_SIZE);
            for s in [4usize, 5usize] {
                assert!(h.processor.controller().is_crypto_slot_configured(s as u8));
                assert_eq!(
                    check_regs.load32(
                        DEFAULT_CRYPTO_CFG_OFFSET + s * CRYPTO_CFG_STRIDE + CRYPTO_CFG_DW16_OFFSET
                    ),
                    0x8000_0008
                );
            }
            assert!(h.backend_state.lock().evicted_slots.is_empty());
        }

        let ok_resp = session.recv_response().await;
        assert_eq!((ok_resp.reqid, ok_resp.status), (2, zx::sys::ZX_OK));
        serve2.await;
        hardware.join().unwrap();

        let regs = FakeMmio::new(&h.mmio_vmo, MMIO_SIZE);
        let hce = HostControllerEnableReg::read(&regs);
        assert!(hce.host_controller_enable());
        assert!(hce.crypto_general_enable());
        assert_eq!(
            regs.load32(DEFAULT_CRYPTO_CFG_OFFSET + 4 * CRYPTO_CFG_STRIDE + CRYPTO_CFG_DW16_OFFSET),
            0x8000_0008
        );
        assert!(!h.processor.controller().is_crypto_slot_configured(5));
        assert_eq!(
            regs.load32(DEFAULT_CRYPTO_CFG_OFFSET + 5 * CRYPTO_CFG_STRIDE + CRYPTO_CFG_DW16_OFFSET),
            0
        );
        assert!(!h.power.lock().await.crypto_slots.contains_key(&5));
        {
            let st = h.backend_state.lock();
            assert_eq!(st.evicted_slots, vec![5]);
            assert_eq!(st.restore_calls, 2);
            assert_eq!(st.restored_slots, vec![vec![4, 5]]);
            assert_eq!(
                st.power_steps,
                vec![
                    "program_key_slot",
                    "program_key_slot",
                    "restore_keys",
                    "restore_keys",
                    "evict_key_slot",
                ]
            );
        }

        session.close().await;
        drop(dev1_proxy);
        serve1.await;
        {
            let mut guard = h.power.lock().await;
            let _ = guard.quiesce().await;
        }
        h.shutdown().await;
        drop(phy_proxy);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_encrypted_io_queues_while_cryptocfg_cleared_across_power_down() {
        let (mmio_vmo, processor) = create_test_processor();
        assert_eq!(processor.controller().enable_inline_crypto(), 64);
        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            None,
            (),
        );
        let mut guard = power.lock().await;
        assert_eq!(guard.restore_keys().await, Err(UfsError::IoError));
        guard.write_crypto_cfg(4, 4096).unwrap();
        let mut utp = fake_utp(&mmio_vmo, &processor);

        // Simulate `PowerDown`: park client IO and power off the controller (`active_crypto_slots`
        // cleared).
        guard.set_state(PowerState::PowerDown, false);
        guard.power_off_after(|mmio| {
            HostControllerEnableReg::from_raw(0).write(mmio);
        });
        assert!(!processor.controller().is_crypto_slot_configured(4));

        let vmo = Arc::new(zx::Vmo::create(PAGE_SIZE).unwrap());
        let (completion, rx) = io_callback();
        let submitter = {
            let processor = Arc::clone(&processor);
            thread::spawn(move || {
                processor.submit_io(
                    0,
                    ScsiOpcode::build_write_10_cdb(0, 1),
                    Some(
                        DataTransfer::write(vmo, 0, PAGE_SIZE as u32)
                            .with_crypto(InlineCryptoConfig { slot: 4, dun: 0x1234_5678_9ABC }),
                    ),
                    completion,
                );
            })
        };
        let mut fut = pin!(rx);
        assert!(wait_async(|| processor.requests().blocked_on_admission() == 1).await);
        assert!(poll!(&mut fut).is_pending());

        // Bring controller back up and restore `CRYPTOCFG[4]` before lifting client IO.
        let ready = Arc::new(Barrier::new(2));
        let ready_hw = Arc::clone(&ready);
        let vmo_hw = mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let hw = thread::spawn(move || {
            let regs = FakeMmio::new(&vmo_hw, MMIO_SIZE);
            ready_hw.wait();
            assert!(wait_until(|| HostControllerEnableReg::read(&regs).0 != 0));
            let slot = wait_for_any_doorbell(&utp);
            let utrd = utp.utrd(slot);
            assert!(utrd.crypto_enabled());
            assert_eq!(utrd.crypto_config_index(), 4);
            assert_eq!(utrd.data_unit_number(), 0x1234_5678_9ABC);
            utp.complete(slot, scsi_response(slot, 0).as_bytes(), OCS_SUCCESS);
        });
        ready.wait();
        guard.reset_and_enable().await.unwrap();
        guard.reinit_after_power_down().unwrap();
        guard.write_crypto_cfg(4, 4096).unwrap();
        guard.set_state(PowerState::Active, false);
        assert_eq!(guard.power(), DevicePowerState::ACTIVE);

        assert_eq!(fut.await.unwrap().io_status(), Ok(()));
        submitter.join().unwrap();
        hw.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_reprogrammed_keyslot_after_power_down_rejects_revoked_session() {
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);
        let h = CryptoTestHarness::with_phy(4, Some(phy_proxy.clone()));
        h.processor.set_io_completer(Arc::new(BlockServerCompleter::new([(0u8, &h.lun0_server)])));
        h.processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 0x3);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        let mut utp = fake_utp(&h.mmio_vmo, &h.processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_ACTIVE_LINK;
        let mut uic_regs = uic_hardware(&h.mmio_vmo, hcs);

        h.power.lock().await.power_down_supported = true;

        let (dev1_proxy, serve1) = h.connect();
        let token1 = dev1_proxy.program_key(&[0x11u8; 64], 4096).await.unwrap().unwrap();
        let session1 = BlockSessionHandle::open(&h.lun0_server).await;
        assert_eq!(session1.session.register_key(token1).await.unwrap(), Ok(4));

        let mmio_for_hw = h.mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let hardware = thread::spawn(move || {
            let mut hw_regs = FakeMmio::new(&mmio_for_hw, MMIO_SIZE);
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            hw_regs.store32(
                DEFAULT_CRYPTO_CFG_OFFSET + 4 * CRYPTO_CFG_STRIDE + CRYPTO_CFG_DW16_OFFSET,
                0,
            );
            complete_power_down_reinit(&mut utp, &mut uic_regs);

            // Only the re-authorized session's write should ring the doorbell.
            let slot = wait_for_any_doorbell(&utp);
            let utrd = utp.utrd(slot);
            assert!(utrd.crypto_enabled());
            assert_eq!(utrd.crypto_config_index(), 4);
            assert_eq!(utrd.data_unit_number(), 0x55);
            utp.complete(slot, scsi_response(slot, 0).as_bytes(), OCS_SUCCESS);
        });

        // Suspend to PowerDown and resume, restoring hardware slot 4.
        {
            let mut guard = h.power.lock().await;
            assert_eq!(guard.suspend().await, Ok(()));
            assert_eq!(guard.power().mode, PowerState::PowerDown);
            guard.resume().await;
            assert_eq!(guard.power(), DevicePowerState::ACTIVE);
        }
        assert!(h.processor.controller().is_crypto_slot_configured(4));

        // Evict hardware slot 4, then reprogram the same hardware slot 4 on a new `Device`.
        drop(dev1_proxy);
        serve1.await;
        assert_eq!(h.backend_state.lock().evicted_slots, vec![4]);
        h.backend_state.lock().next_slot = 4;

        let (dev2_proxy, serve2) = h.connect();
        let token2 = dev2_proxy.program_key(&[0x22u8; 64], 4096).await.unwrap().unwrap();
        assert!(h.processor.controller().is_crypto_slot_configured(4));

        // `session1`'s revoked authorization on recycled slot 4 fails with `ACCESS_DENIED`.
        session1.send_encrypted_write(1, 4, 0x44);
        let stale = session1.recv_response().await;
        assert_eq!((stale.reqid, stale.status), (1, zx::Status::ACCESS_DENIED.into_raw()));

        // A session registered with the new token succeeds on slot 4.
        let session2 = BlockSessionHandle::open(&h.lun0_server).await;
        assert_eq!(session2.session.register_key(token2).await.unwrap(), Ok(4));
        session2.send_encrypted_write(2, 4, 0x55);
        let ok = session2.recv_response().await;
        assert_eq!((ok.reqid, ok.status), (2, zx::sys::ZX_OK));
        hardware.join().unwrap();

        session1.close().await;
        session2.close().await;
        drop(dev2_proxy);
        serve2.await;
        {
            let mut guard = h.power.lock().await;
            let _ = guard.quiesce().await;
        }
        h.shutdown().await;
        drop(phy_proxy);
        phy_task.await;
    }
}
