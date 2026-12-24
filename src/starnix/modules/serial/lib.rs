// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "512"]

use anyhow::Error;
use fidl::endpoints::ClientEnd;
use fidl_fuchsia_hardware_serial as fserial;
use starnix_core::device::kobject::DeviceMetadata;
use starnix_core::device::terminal::{Terminal, TtyState};
use starnix_core::device::{DeviceMode, DeviceOps};
use starnix_core::task::dynamic_thread_spawner::SpawnRequestBuilder;
use starnix_core::task::{CurrentTask, EventHandler, Kernel, ThreadLockupDetector, Waiter};
use starnix_core::vfs::{FileOps, FsString, NamespaceNode, VecInputBuffer, VecOutputBuffer};
use starnix_modules_devpts::{TtyFile, new_pts_fs_with_state};
use starnix_uapi::auth::FsCred;
use starnix_uapi::device_id::{DeviceId, TTY_MAJOR};
use starnix_uapi::errors::Errno;
use starnix_uapi::from_status_like_fdio;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::vfs::FdEvents;
use std::sync::Arc;

struct ForwardTask {
    terminal: Arc<Terminal>,
    serial_proxy: Arc<fserial::DeviceSynchronousProxy>,
}

impl ForwardTask {
    fn new(
        terminal: Arc<Terminal>,
        serial_proxy: Arc<fserial::DeviceSynchronousProxy>,
    ) -> Result<Self, Errno> {
        terminal.try_main_open()?;
        Ok(Self { terminal, serial_proxy })
    }

    fn spawn_reader(&self, kernel: &Kernel) {
        let terminal = self.terminal.clone();
        let serial_proxy = self.serial_proxy.clone();
        let closure = move |current_task: &CurrentTask| {
            let _result = move || -> Result<(), Error> {
                let waiter = Waiter::new();
                loop {
                    // Register edge triggered waiter for POLLOUT on terminal main side
                    // This is waiting for the terminal to flag it can receive data
                    terminal.main_wait_async(&waiter, FdEvents::POLLOUT, EventHandler::None);

                    // Only await the event if it is not already asserted
                    if !terminal.main_query_events().contains(FdEvents::POLLOUT) {
                        waiter.wait(current_task)?;
                    }

                    let data = {
                        let _waiting_guard = ThreadLockupDetector::pause_tracking();
                        serial_proxy
                            .read(zx::MonotonicInstant::INFINITE)?
                            .map_err(|e: i32| from_status_like_fdio!(zx::Status::err_from_raw(e)))?
                    };
                    terminal.main_write(&mut VecInputBuffer::from(data))?;
                }
            }();
        };
        let req = SpawnRequestBuilder::new()
            .with_debug_name("serial-reader")
            .with_sync_closure(closure)
            .build();
        kernel.kthreads.spawner().spawn_from_request(req);
    }

    fn spawn_writer(&self, kernel: &Kernel) {
        let terminal = self.terminal.clone();
        let serial_proxy = self.serial_proxy.clone();
        let closure = move |current_task: &CurrentTask| {
            let _result = move || -> Result<(), Error> {
                let waiter = Waiter::new();
                loop {
                    // Register edge triggered waiter for POLLIN on terminal main side
                    // This is waiting for the terminal to flag it has data to send
                    terminal.main_wait_async(&waiter, FdEvents::POLLIN, EventHandler::None);

                    // Only await the event if it is not already asserted
                    if !terminal.main_query_events().contains(FdEvents::POLLIN) {
                        waiter.wait(current_task)?;
                    }

                    let size = terminal.read().get_available_read_size(true);
                    let mut buffer = VecOutputBuffer::new(size);
                    terminal.main_read(&mut buffer)?;
                    serial_proxy
                        .write(buffer.data(), zx::MonotonicInstant::INFINITE)?
                        .map_err(|e: i32| from_status_like_fdio!(zx::Status::err_from_raw(e)))?;
                }
            }();
        };
        let req = SpawnRequestBuilder::new()
            .with_debug_name("serial-writer")
            .with_sync_closure(closure)
            .build();
        kernel.kthreads.spawner().spawn_from_request(req);
    }
}

impl Drop for ForwardTask {
    fn drop(&mut self) {
        self.terminal.main_close();
        // TODO: How do we terminate the spawned threads?
    }
}

#[derive(Clone)]
pub struct SerialDevice {
    terminal: Arc<Terminal>,
    _forward_task: Arc<ForwardTask>,
}

impl SerialDevice {
    /// Create a serial device attached to the given fuchsia.hardware.serial endpoint.
    ///
    /// To register the device, call `register_serial_device`.
    pub fn new(
        kernel: &Kernel,
        serial_device: ClientEnd<fserial::DeviceMarker>,
        creds: FsCred,
    ) -> Result<Self, Errno> {
        let state = Arc::new(TtyState::default());
        let fs = new_pts_fs_with_state(kernel, Default::default(), state.clone())?;
        let terminal = state.get_next_terminal(fs.root().clone(), creds)?;
        // Serial devices are not locked PTYs and can be opened immediately (including via
        // `/dev/tty`).
        terminal.write().line_discipline.locked = false;

        let serial_proxy = Arc::new(serial_device.into_sync_proxy());
        let forward_task = ForwardTask::new(terminal.clone(), serial_proxy)?;
        forward_task.spawn_reader(kernel);
        forward_task.spawn_writer(kernel);

        Ok(Self { terminal, _forward_task: Arc::new(forward_task) })
    }
}

impl DeviceOps for SerialDevice {
    fn open(
        &self,
        _current_task: &CurrentTask,
        _id: DeviceId,
        _node: &NamespaceNode,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        Ok(Box::new(TtyFile::new(self.terminal.clone())?))
    }
}

/// Register the given serial device.
///
/// The `index` should be the numerical value associated with the device. For example, if you want
/// to register /dev/ttyS<n>, then `index` should be `n`.
pub fn register_serial_device(
    kernel: &Kernel,
    index: u32,
    serial_device: SerialDevice,
) -> Result<(), Errno> {
    // See https://www.kernel.org/doc/Documentation/admin-guide/devices.txt
    //  64 = /dev/ttyS0    First UART serial port
    const SERIAL_MINOR_BASE: u32 = 64;

    let name = FsString::from(format!("ttyS{}", index));

    let registry = &kernel.device_registry;
    registry.add_device(
        kernel,
        name.as_ref(),
        DeviceMetadata::new(
            name.clone(),
            DeviceId::new(TTY_MAJOR, SERIAL_MINOR_BASE + index),
            DeviceMode::Char,
        ),
        registry.objects.tty_class(),
        serial_device,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::fs::devtmpfs::DevTmpFs;
    use starnix_core::task::KernelFeatures;
    use starnix_core::testing::spawn_kernel_with_features_and_run;
    use starnix_core::vfs::{FileHandle, FsStr};
    use starnix_modules_devpts::tty_device_init;
    use starnix_uapi::{TIOCNOTTY, TIOCSCTTY, error};

    fn open_devtmpfs(
        current_task: &CurrentTask,
        name: &FsStr,
        flags: OpenFlags,
    ) -> Result<FileHandle, Errno> {
        let devfs = DevTmpFs::from_kernel(current_task.kernel());
        let root = NamespaceNode::new_anonymous(devfs.root().clone());
        let node = root.lookup_child(current_task, &mut Default::default(), name)?;
        node.open(current_task, flags)
    }

    #[::fuchsia::test]
    async fn test_serial_device_open_and_dev_tty() {
        spawn_kernel_with_features_and_run(
            async |task| {
                let kernel = task.kernel();
                tty_device_init(kernel).expect("tty_device_init");

                let (client_end, server_end) =
                    fidl::endpoints::create_endpoints::<fserial::DeviceMarker>();
                // Drop the server end so the background reader/writer kthreads exit once woken.
                std::mem::drop(server_end);

                let serial_device =
                    SerialDevice::new(kernel, client_end, FsCred::root()).expect("SerialDevice");
                register_serial_device(kernel, 0, serial_device).expect("register_serial_device");

                let serial_file =
                    open_devtmpfs(task, "ttyS0".into(), OpenFlags::RDWR | OpenFlags::NOCTTY)
                        .expect("open ttyS0");
                assert!(task.thread_group().controlling_terminal().is_none());

                serial_file
                    .ioctl(task, TIOCSCTTY, Default::default())
                    .expect("TIOCSCTTY on serial device");
                assert!(task.thread_group().controlling_terminal().is_some());

                let tty_file = open_devtmpfs(task, "tty".into(), OpenFlags::RDWR)
                    .expect("open /dev/tty for serial controlling terminal");
                // Wake the background writer kthread so it observes PEER_CLOSED and exits cleanly.
                assert_eq!(tty_file.write(task, &mut VecInputBuffer::new(b"x")), Ok(1));

                tty_file.ioctl(task, TIOCNOTTY, Default::default()).expect("TIOCNOTTY on /dev/tty");
                assert!(task.thread_group().controlling_terminal().is_none());
                assert_eq!(
                    open_devtmpfs(task, "tty".into(), OpenFlags::RDWR).map(|_| ()),
                    error!(ENXIO)
                );
            },
            KernelFeatures { devtmpfs: true, ..Default::default() },
        )
        .await;
    }
}
