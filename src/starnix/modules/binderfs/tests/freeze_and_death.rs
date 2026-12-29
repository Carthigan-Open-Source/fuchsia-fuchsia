// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{BinderProcessFixture, clone_sibling_task, mmap_shared_memory, register_binder_object};
use crate::binder::{BinderConnection, BinderDevice, OperationContext};
use crate::objects::{
    BinderObjectFlags, Handle, LocalBinderObject, RefCountActions, TransactionData,
};
use crate::process::BinderProcess;
use crate::shared_memory::TransactionBuffers;
use crate::thread::{Command, QueuedCommand, RegistrationState, TransactionError, TransactionRole};
use assert_matches::assert_matches;
use starnix_core::device::DeviceOps;
use starnix_core::execution::execute_task;
use starnix_core::mm::{
    DesiredAddress, MappingName, MappingOptions, MemoryAccessorExt, PAGE_SIZE, ProtectionFlags,
};
use starnix_core::task::{CurrentTask, EventHandler, ExitStatus, ReadyItem, ReadyItemKey, Waiter};
use starnix_core::testing::*;
use starnix_core::vfs::{Anon, FileHandle, FileObject, anon_fs};
use starnix_sync::{EventHandlerReadyQueueLock, LockDepMutex};
use starnix_syscalls::SUCCESS;
use starnix_types::ownership::{Releasable, WeakRef};
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    BINDER_CURRENT_PROTOCOL_VERSION, binder_extended_error, binder_freeze_info,
    binder_frozen_state_info, binder_frozen_status_info, binder_node_info_for_ref,
    binder_transaction_data, binder_transaction_data__bindgen_ty_1, binder_transaction_data_sg,
    binder_uintptr_t, binder_version, binder_write_read, errno, flat_binder_object,
    transaction_flags_TF_ONE_WAY, uapi,
};
use std::collections::VecDeque;
use std::ops::Deref;
use std::sync::Arc;

/// Opens the binder device, creating an instance associated with `current_task`'s process.
fn open_binder_fd(current_task: &CurrentTask, binder_driver: &BinderDevice) -> FileHandle {
    // `open()` requires an `FsNode` so create one in `AnonFs`.
    let fs = anon_fs(current_task.kernel());
    let node = create_namespace_node_for_testing(&fs, Anon::new_for_binder_device());

    let binder = binder_driver
        .open(&current_task, DeviceId::NONE, &node, OpenFlags::RDWR)
        .expect("binder dev open failed");
    FileObject::new_anonymous(current_task, binder, node.entry.node.clone(), OpenFlags::RDWR)
}

#[fuchsia::test]
async fn close_binder() {
    spawn_kernel_and_run(async |current_task| {
        let binder_driver = BinderDevice::default();

        let binder_fd = open_binder_fd(&current_task, &binder_driver);
        let binder_connection =
            binder_fd.downcast_file::<BinderConnection>().expect("must be a BinderConnection");
        let identifier = binder_connection.identifier();

        // Ensure that the binder driver has created process state.
        binder_driver
            .find_process(identifier)
            .expect("failed to find process")
            .release(current_task.kernel());

        // Close the file descriptor.
        std::mem::drop(binder_fd);
        current_task.trigger_delayed_releaser();

        // Verify that the process state no longer exists.
        binder_driver.find_process(identifier).expect_err("process was not cleaned up");
    })
    .await;
}

#[fuchsia::test]
async fn connect_to_multiple_binder() {
    spawn_kernel_and_run(async |current_task| {
        let driver = BinderDevice::default();

        // Opening the driver twice from the same task must succeed.
        let _d1 = open_binder_fd(&current_task, &driver);
        let _d2 = open_binder_fd(&current_task, &driver);
    })
    .await;
}

#[fuchsia::test]
async fn flush_kicks_threads() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        // Open the binder device, which creates an instance of the binder device associated
        // with the process.
        let binder_fd = open_binder_fd(&current_task, &device);
        let binder_connection =
            binder_fd.downcast_file::<BinderConnection>().expect("must be a BinderConnection");
        let binder_proc = binder_connection.proc().unwrap();
        let binder_thread = binder_proc.find_or_register_thread(&current_task.task).unwrap();

        let thread = std::thread::spawn({
            let task = current_task.weak_task();
            let binder_proc = WeakRef::<BinderProcess>::from(&binder_proc);

            move || {
                let task = if let Some(task) = task.upgrade() {
                    task
                } else {
                    return;
                };
                let binder_proc = if let Some(binder_proc) = binder_proc.upgrade() {
                    binder_proc
                } else {
                    return;
                };
                // Wait for the task to start waiting.
                while !task.read().is_blocked() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                // Do the kick.
                binder_proc.kick_all_threads();
            }
        });

        let context = OperationContext::new(
            current_task,
            &binder_proc,
            &binder_thread,
            binder_proc.get_memory_accessor(current_task, None),
        );
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &context,
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .unwrap();
        assert_eq!(bytes_read, 0);
        thread.join().expect("join");
        binder_thread.release(current_task.kernel());
        binder_proc.release(current_task.kernel());
    })
    .await;
}

#[fuchsia::test]
async fn death_notification_fires_when_process_dies() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Register an object with the owner.
        let guard = sender
            .proc
            .lock()
            .find_or_register_object(
                &sender.thread,
                LocalBinderObject {
                    weak_ref_addr: UserAddress::from(0x0000000000000001),
                    strong_ref_addr: UserAddress::from(0x0000000000000002),
                },
                BinderObjectFlags::empty(),
            )
            .expect("find_or_register_object");

        // Insert a handle to the object in the client. This also retains a strong reference.
        let handle = receiver
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        const DEATH_NOTIFICATION_COOKIE: binder_uintptr_t = 0xDEADBEEF;

        // Register a death notification handler.
        receiver
            .proc
            .handle_request_death_notification(handle, DEATH_NOTIFICATION_COOKIE)
            .expect("request death notification");

        // Now the owner process dies.
        std::mem::drop(sender);

        // The client process should have a notification waiting.
        assert_matches!(
            receiver.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::DeadBinder(DEATH_NOTIFICATION_COOKIE), .. })
        );

        // While handling BR_DEAD_BINDER, libbinder clears the death notification before calling
        // the death recipients. BR_CLEAR_DEATH_NOTIFICATION_DONE lets libbinder release the
        // proxy, so it must wait for BC_DEAD_BINDER_DONE.
        receiver
            .proc
            .handle_clear_death_notification(handle, DEATH_NOTIFICATION_COOKIE)
            .expect("clear death notification");
        assert!(receiver.proc.lock().command_queue.is_empty());
        assert!(receiver.thread.lock().command_queue.is_empty());
        receiver.proc.handle_dead_binder_done(DEATH_NOTIFICATION_COOKIE);
        assert_matches!(
            receiver.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::ClearDeathNotificationDone(DEATH_NOTIFICATION_COOKIE),
                ..
            })
        );
    })
    .await;
}

#[fuchsia::test]
async fn death_notification_fires_when_request_for_death_notification_is_made_on_dead_binder() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Register an object with the sender.
        let guard = sender
            .proc
            .lock()
            .find_or_register_object(
                &sender.thread,
                LocalBinderObject {
                    weak_ref_addr: UserAddress::from(0x0000000000000001),
                    strong_ref_addr: UserAddress::from(0x0000000000000002),
                },
                BinderObjectFlags::empty(),
            )
            .expect("find_or_register_object");

        // Insert a handle to the object in the receiver. This also retains a strong reference.
        let handle = receiver
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Now the sender process dies.
        std::mem::drop(sender);

        const DEATH_NOTIFICATION_COOKIE: binder_uintptr_t = 0xDEADBEEF;

        // Register a death notification handler. A duplicate request before clearing is
        // ignored, even though the binder is already dead.
        for _ in 0..2 {
            receiver
                .proc
                .handle_request_death_notification(handle, DEATH_NOTIFICATION_COOKIE)
                .expect("request death notification");
        }

        // The receiver thread should not have a notification, as the calling thread is not allowed
        // to receive it, or else a deadlock may occur if the thread is in the middle of a
        // transaction. Since there is only one thread, check the process command queue.
        assert_eq!(receiver.proc.lock().command_queue.len(), 1);
        assert_matches!(
            receiver.proc.lock().command_queue.front(),
            Some(QueuedCommand { command: Command::DeadBinder(DEATH_NOTIFICATION_COOKIE), .. })
        );

        // Before reading BR_DEAD_BINDER, the receiver replaces its only death recipient, so
        // libbinder clears the death notification and requests it again. Like in Linux, this
        // does not cancel the pending BR_DEAD_BINDER, and fires a new one.
        receiver
            .proc
            .handle_clear_death_notification(handle, DEATH_NOTIFICATION_COOKIE)
            .expect("clear death notification");
        receiver
            .proc
            .handle_request_death_notification(handle, DEATH_NOTIFICATION_COOKIE)
            .expect("request death notification again");
        for _ in 0..2 {
            assert_matches!(
                receiver.proc.lock().command_queue.pop_front(),
                Some(QueuedCommand { command: Command::DeadBinder(DEATH_NOTIFICATION_COOKIE), .. })
            );
        }

        // Handling the first BR_DEAD_BINDER clears the new notification. Each clear is only
        // acknowledged once a BR_DEAD_BINDER is done.
        receiver
            .proc
            .handle_clear_death_notification(handle, DEATH_NOTIFICATION_COOKIE)
            .expect("clear death notification again");
        assert!(receiver.proc.lock().command_queue.is_empty());
        for _ in 0..2 {
            receiver.proc.handle_dead_binder_done(DEATH_NOTIFICATION_COOKIE);
            assert_matches!(
                receiver.proc.lock().command_queue.pop_front(),
                Some(QueuedCommand {
                    command: Command::ClearDeathNotificationDone(DEATH_NOTIFICATION_COOKIE),
                    ..
                })
            );
        }
        assert!(receiver.proc.lock().death_notifications.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn death_notification_is_cleared_before_process_dies() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        // Register an object with the owner.
        let guard = owner
            .proc
            .lock()
            .find_or_register_object(
                &owner.thread,
                LocalBinderObject {
                    weak_ref_addr: UserAddress::from(0x0000000000000001),
                    strong_ref_addr: UserAddress::from(0x0000000000000002),
                },
                BinderObjectFlags::empty(),
            )
            .expect("find_or_register_object");

        // Insert a handle to the object in the client. This also retains a strong reference.
        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        let death_notification_cookie = 0xDEADBEEF;

        // Register a death notification handler.
        client
            .proc
            .handle_request_death_notification(handle, death_notification_cookie)
            .expect("request death notification");

        // Now clear the death notification handler. A second clear is ignored.
        for _ in 0..2 {
            client
                .proc
                .handle_clear_death_notification(handle, death_notification_cookie)
                .expect("clear death notification");
        }

        // Check that the client received an acknowlgement
        {
            let queue = &mut client.proc.lock().command_queue;
            assert_eq!(queue.len(), 1);
            assert_matches!(
                queue.front().unwrap(),
                QueuedCommand { command: Command::ClearDeathNotificationDone(_), .. }
            );

            // Clear the command queue.
            queue.clear();
        }

        // Pretend the client thread is waiting for commands, so that it can be scheduled commands.
        let _fake_waiter = {
            let mut state = client.thread.lock();
            state.registration = RegistrationState::Main;
            state.begin_wait()
        };

        // Clearing the death notification unsubscribed the client from the owner. Even if it
        // could not, because the clear raced with the release of the owner, no notification
        // may follow the acknowledgement.
        assert!(owner.proc.lock().death_subscribers.is_empty());
        owner
            .proc
            .lock()
            .death_subscribers
            .push((client.proc.weak_self.clone(), death_notification_cookie));

        // Now the owner process dies.
        std::mem::drop(owner);

        // The client thread should have no notification.
        assert!(client.thread.lock().command_queue.is_empty());

        // The client process should have no notification.
        assert!(client.proc.lock().command_queue.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn no_reply_when_transaction_before_process_frozen() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Insert a binder object for the receiver, and grab a handle to it in the sender.
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Construct a synchronous transaction to send from the sender to the receiver.
        const FIRST_TRANSACTION_CODE: u32 = 42;
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: FIRST_TRANSACTION_CODE,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        // Make the receiver thread look eligible for transactions.
        // Pretend the client thread is waiting for commands, so that it can be scheduled
        // commands.
        let _fake_waiter = {
            let mut thread_state = receiver.thread.lock();
            thread_state.registration = RegistrationState::Main;
            thread_state.begin_wait()
        };

        // Submit the transaction.
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
            .expect("failed to handle the transaction");

        // Check that the sending thread has a TwoWayTransactionComplete command waiting.
        assert_matches!(
            sender.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::TwoWayTransactionComplete, .. })
        );
        assert!(sender.thread.lock().command_queue.is_empty());

        // Check that the receiving process has a transaction scheduled.
        assert_matches!(
            receiver.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::Transaction { .. }, .. })
        );

        // Freeze the receiver process.
        receiver.proc.freeze_state.lock().freeze(&receiver.proc.weak_self);

        // Check that there is a frozen reply command for the sending thread.
        assert!(sender.thread.lock().command_queue.commands.is_empty());
        assert_matches!(sender.thread.lock().transactions.pop(), Some(TransactionRole::Sender(_)));
    })
    .await;
}

#[fuchsia::test]
async fn frozen_info_reports_pending_transactions() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        const FIRST_TRANSACTION_CODE: u32 = 42;
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: FIRST_TRANSACTION_CODE,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
            .expect("handle_transaction");

        let request_buffer_addr = match receiver.proc.lock().command_queue.front() {
            Some(QueuedCommand {
                command:
                    Command::Transaction {
                        data: TransactionData { buffers: TransactionBuffers { data, .. }, .. },
                        ..
                    },
                ..
            }) => data.address,
            other => panic!("expected unread Command::Transaction, got {:?}", other),
        };

        let status_addr = map_object_anywhere(
            current_task,
            &binder_frozen_status_info { pid: 0, sync_recv: 0, async_recv: 0 },
        );
        let query_sync_recv = |pid: u32| -> u32 {
            sender
                .proc
                .get_memory_accessor(current_task, None)
                .write_object(
                    UserRef::<binder_frozen_status_info>::new(status_addr),
                    &binder_frozen_status_info { pid, sync_recv: 0, async_recv: 0 },
                )
                .expect("write binder_frozen_status_info");
            device
                .ioctl(
                    current_task,
                    &sender.proc,
                    None,
                    uapi::BINDER_GET_FROZEN_INFO,
                    status_addr.into(),
                    Vec::new(),
                )
                .expect("BINDER_GET_FROZEN_INFO ioctl");
            sender
                .proc
                .get_memory_accessor(current_task, None)
                .read_object(UserRef::<binder_frozen_status_info>::new(status_addr))
                .expect("read binder_frozen_status_info")
                .sync_recv
        };

        let receiver_pid = receiver.proc.key.id as u32;
        let sender_pid = sender.proc.key.id as u32;

        // While the transaction is unread in `active_transactions`, bit 1 of `sync_recv` is
        // set on both the receiver and the sender.
        assert_eq!(query_sync_recv(receiver_pid) & 0b10, 0b10);
        assert_eq!(query_sync_recv(sender_pid) & 0b10, 0b10);

        // Dequeue `BR_TRANSACTION` on the receiver thread and free the transaction buffer
        // (`BC_FREE_BUFFER`). While the transaction remains on `receiver.thread`'s
        // `transactions` stack, bit 1 of `sync_recv` stays set.
        let receiver_context = OperationContext::new(
            receiver.task(),
            &receiver.proc,
            &receiver.thread,
            receiver.task().task.deref(),
        );
        let receiver_read_buf = map_memory(receiver.task(), UserAddress::default(), *PAGE_SIZE);
        device
            .handle_thread_read(
                &receiver_context,
                &UserBuffer { address: receiver_read_buf, length: *PAGE_SIZE as usize },
            )
            .expect("receiver handle_thread_read");
        receiver.proc.handle_free_buffer(request_buffer_addr).expect("receiver handle_free_buffer");
        assert!(!receiver.thread.lock().transactions.is_empty());
        assert_eq!(query_sync_recv(receiver_pid) & 0b10, 0b10);
        assert_eq!(query_sync_recv(sender_pid) & 0b10, 0b10);

        // Send `BC_REPLY` from the receiver. The receiver's pending transaction state clears,
        // while the sender's pending transaction state remains set until `BR_REPLY` is read.
        let reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: FIRST_TRANSACTION_CODE,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device.handle_reply(&receiver_context, &mut Vec::new(), reply).expect("handle_reply");
        assert_eq!(query_sync_recv(receiver_pid) & 0b10, 0);
        assert_eq!(query_sync_recv(sender_pid) & 0b10, 0b10);

        // Once the sender reads `BR_REPLY`, bit 1 of `sync_recv` is cleared on the sender too.
        let sender_read_buf = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        device
            .handle_thread_read(
                &sender.context(current_task),
                &UserBuffer { address: sender_read_buf, length: *PAGE_SIZE as usize },
            )
            .expect("sender handle_thread_read");
        assert_eq!(query_sync_recv(receiver_pid) & 0b10, 0);
        assert_eq!(query_sync_recv(sender_pid) & 0b10, 0);
    })
    .await;
}

#[fuchsia::test]
async fn thread_exit_clears_unread_pending_transaction() {
    spawn_kernel_and_run(async |current_task| {
        let kernel = current_task.kernel();
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Register a worker thread on `receiver.proc` and make it available so the incoming
        // synchronous transaction is queued directly on the worker thread's `command_queue`.
        let worker_task = clone_sibling_task(receiver.task());
        let worker_thread = receiver
            .proc
            .find_or_register_thread(&worker_task.task)
            .expect("register worker thread");
        let fake_waiter = {
            let mut thread_state = worker_thread.lock();
            thread_state.registration = RegistrationState::Main;
            thread_state.begin_wait()
        };

        const FIRST_TRANSACTION_CODE: u32 = 42;
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: FIRST_TRANSACTION_CODE,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
            .expect("handle_transaction");
        assert_matches!(
            worker_thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::Transaction { .. }, .. })
        );

        drop(fake_waiter);
        worker_thread.release(kernel);

        let freeze_info_addr = map_object_anywhere(
            current_task,
            &binder_freeze_info { pid: receiver.proc.key.id as u32, enable: 1, timeout_ms: 0 },
        );
        let frozen_status_addr = map_object_anywhere(
            current_task,
            &binder_frozen_status_info {
                pid: receiver.proc.key.id as u32,
                sync_recv: 0,
                async_recv: 0,
            },
        );

        assert_eq!(
            device.ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_FREEZE,
                freeze_info_addr.into(),
                Vec::new(),
            ),
            Err(errno!(EAGAIN))
        );

        // Have the target worker thread exit via `BINDER_THREAD_EXIT` while the unread
        // `Command::Transaction` is still in its thread `command_queue`.
        device
            .ioctl(
                &worker_task,
                &receiver.proc,
                None,
                uapi::BINDER_THREAD_EXIT,
                UserAddress::NULL.into(),
                Vec::new(),
            )
            .expect("BINDER_THREAD_EXIT ioctl");

        device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_GET_FROZEN_INFO,
                frozen_status_addr.into(),
                Vec::new(),
            )
            .expect("BINDER_GET_FROZEN_INFO ioctl");
        let status = receiver
            .proc
            .get_memory_accessor(current_task, None)
            .read_object(UserRef::<binder_frozen_status_info>::new(frozen_status_addr))
            .expect("read binder_frozen_status_info");
        assert_eq!(status.sync_recv & 0b10, 0);

        device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_FREEZE,
                freeze_info_addr.into(),
                Vec::new(),
            )
            .expect("BINDER_FREEZE after BINDER_THREAD_EXIT");

        worker_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn freeze_timeout_rolls_back_with_pending_transaction() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 1,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
            .expect("handle_transaction");

        let freeze_info_address = map_object_anywhere(
            current_task,
            &binder_freeze_info { pid: receiver.proc.key.id as u32, enable: 1, timeout_ms: 1 },
        );
        assert_eq!(
            device.ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_FREEZE,
                freeze_info_address.into(),
                Vec::new(),
            ),
            Err(errno!(EAGAIN))
        );
        assert!(!receiver.proc.freeze_state.lock().freeze_status.frozen);
        assert_eq!(receiver.proc.freeze_state.lock().freezing_count, 0);
    })
    .await;
}

async fn run_freeze_with_buffered_oneway(concurrent_thaw: bool) {
    spawn_kernel_and_run(async move |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Submit a two-way transaction and pop it from `command_queue` so `receiver` has an
        // active pending transaction while its queues are otherwise empty.
        let two_way_transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 1,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), two_way_transaction)
            .expect("two-way handle_transaction");
        assert_matches!(
            receiver.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::Transaction { .. }, .. })
        );
        assert_matches!(
            sender.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::TwoWayTransactionComplete, .. })
        );

        let process_poll_waiter = Waiter::new();
        let _process_poll_canceler = receiver.proc.process_waiters.wait_async_fd_events(
            &process_poll_waiter,
            FdEvents::POLLIN,
            EventHandler::None,
        );
        let wait_guard = {
            let mut state = receiver.thread.lock();
            state.registration = RegistrationState::Main;
            state.begin_wait()
        };

        let target_pid = receiver.proc.key.id as u32;
        let timeout_ms = if concurrent_thaw { 5000 } else { 1000 };
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let device_clone = device.clone();
        let freezer_task_builder = current_task
            .clone_task(0, None, UserRef::default(), UserRef::default(), UserRef::default())
            .expect("clone freezer task");
        execute_task(
            freezer_task_builder,
            move |spawned_task| {
                let freezer = BinderProcessFixture::new_current(spawned_task, &device_clone);
                let freeze_addr = map_object_anywhere(
                    spawned_task,
                    &binder_freeze_info { pid: target_pid, enable: 1, timeout_ms },
                );
                ready_tx.send(spawned_task.weak_task()).expect("send freezer task");
                let res = device_clone.ioctl(
                    spawned_task,
                    &freezer.proc,
                    None,
                    uapi::BINDER_FREEZE,
                    freeze_addr.into(),
                    Vec::new(),
                );
                drop(freezer);
                let _ = result_tx.send(res);
                spawned_task.write().set_exiting(ExitStatus::Exit(0));
                Err(errno!(EHWPOISON))
            },
            |_| {},
        )
        .expect("execute freezer task");

        let freezer_task = ready_rx.recv().expect("recv freezer task");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !freezer_task
            .upgrade()
            .expect("freezer task exited before blocking")
            .read()
            .is_blocked()
            || !receiver.proc.freeze_state.lock().freeze_status.frozen
        {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for freezer task to block"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        // Buffer a oneway transaction while `BINDER_FREEZE` is waiting.
        let oneway_transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 2,
                flags: transaction_flags_TF_ONE_WAY,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), oneway_transaction)
            .expect("oneway handle_transaction");
        assert_matches!(
            sender.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::PendingFrozen, .. })
        );
        assert!(!receiver.proc.lock().has_runnable_commands());
        assert_eq!(
            process_poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Err(errno!(ETIMEDOUT))
        );

        if concurrent_thaw {
            let thaw_addr = map_object_anywhere(
                current_task,
                &binder_freeze_info { pid: target_pid, enable: 0, timeout_ms: 0 },
            );
            device
                .ioctl(
                    current_task,
                    &sender.proc,
                    None,
                    uapi::BINDER_FREEZE,
                    thaw_addr.into(),
                    Vec::new(),
                )
                .expect("concurrent thaw");
        }

        assert_eq!(result_rx.recv().expect("recv freezer result"), Err(errno!(EAGAIN)));
        {
            let freeze_state = receiver.proc.freeze_state.lock();
            assert!(!freeze_state.freeze_status.frozen);
            assert!(!freeze_state.committed_frozen);
            assert_eq!(freeze_state.freezing_count, 0);
        }
        assert!(receiver.proc.lock().has_runnable_commands());
        assert_eq!(
            process_poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Ok(())
        );
        assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
    })
    .await;
}

#[fuchsia::test]
async fn freeze_timeout_unfreezes_buffered_oneway_and_wakes_waiters() {
    run_freeze_with_buffered_oneway(false).await;
}

#[fuchsia::test]
async fn freeze_concurrent_thaw_cancels_wait_loop_with_buffered_oneway() {
    run_freeze_with_buffered_oneway(true).await;
}

#[fuchsia::test]
async fn frozen_reply_when_process_frozen() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Insert a binder object for the receiver, and grab a handle to it in the sender.
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Freeze the receiver process.
        let freeze_info_address = map_object_anywhere(
            &current_task,
            &binder_freeze_info { pid: receiver.proc.key.id as u32, enable: 1, timeout_ms: 1000 },
        );
        device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_FREEZE,
                freeze_info_address.into(),
                Vec::new(),
            )
            .expect("BINDER_FREEZE ioctl");

        // Construct a synchronous transaction to send from the sender to the receiver.
        const FIRST_TRANSACTION_CODE: u32 = 42;
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: FIRST_TRANSACTION_CODE,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        // Submit the transaction.
        assert_matches!(
            device.handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction,),
            Err(TransactionError::Frozen)
        );

        // Check that there are no commands waiting for the sending thread.
        assert!(sender.thread.lock().command_queue.is_empty());
        assert!(sender.thread.lock().transactions.is_empty());

        // Check the frozen info
        let frozen_status_info_address = map_object_anywhere(
            &current_task,
            &binder_frozen_status_info {
                pid: receiver.proc.key.id as u32,
                sync_recv: 0,
                async_recv: 0,
            },
        );
        device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_GET_FROZEN_INFO,
                frozen_status_info_address.into(),
                Vec::new(),
            )
            .expect("BINDER_GET_FROZEN_INFO ioctl");
        let read_frozen_status_info = receiver
            .proc
            .get_memory_accessor(current_task, None)
            .read_object(UserRef::<binder_frozen_status_info>::new(frozen_status_info_address))
            .expect("read returned binder frozen status");
        assert_eq!(read_frozen_status_info.sync_recv, 1);
        assert_eq!(read_frozen_status_info.async_recv, 0);

        // Submit two oneway transactions to the frozen receiver process. The first is queued
        // on `receiver.proc`'s `command_queue` with `handling_oneway_transaction = true` and
        // the second is queued in `object.oneway_transactions`. Both should be buffered
        // without setting bit 1 (pending transactions) of sync_recv or causing a subsequent
        // BINDER_FREEZE(enable=1) to fail with EAGAIN.
        let oneway_transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: FIRST_TRANSACTION_CODE,
                flags: transaction_flags_TF_ONE_WAY,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        for _ in 0..2 {
            device
                .handle_transaction(
                    &sender.context(current_task),
                    &mut Vec::new(),
                    oneway_transaction,
                )
                .expect("oneway transaction to frozen process");
            assert_matches!(
                sender.thread.lock().command_queue.pop_front(),
                Some(QueuedCommand { command: Command::PendingFrozen, .. })
            );
        }
        assert!(!receiver.proc.lock().has_runnable_commands());

        device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_GET_FROZEN_INFO,
                frozen_status_info_address.into(),
                Vec::new(),
            )
            .expect("BINDER_GET_FROZEN_INFO ioctl after oneway");
        let read_frozen_status_info = receiver
            .proc
            .get_memory_accessor(current_task, None)
            .read_object(UserRef::<binder_frozen_status_info>::new(frozen_status_info_address))
            .expect("read returned binder frozen status");
        assert_eq!(read_frozen_status_info.sync_recv, 1);
        assert_eq!(read_frozen_status_info.async_recv, 1);

        let nonblocking_freeze_address = map_object_anywhere(
            &current_task,
            &binder_freeze_info { pid: receiver.proc.key.id as u32, enable: 1, timeout_ms: 0 },
        );
        device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_FREEZE,
                nonblocking_freeze_address.into(),
                Vec::new(),
            )
            .expect("re-freezing process with buffered frozen oneway transaction");

        // Thawing the process promotes the buffered oneway transaction to pending, so
        // BINDER_GET_FROZEN_INFO reports bit 1 of sync_recv set and a subsequent non-blocking
        // BINDER_FREEZE(enable=1) fails with EAGAIN until the buffer is freed.
        let thaw_address = map_object_anywhere(
            &current_task,
            &binder_freeze_info { pid: receiver.proc.key.id as u32, enable: 0, timeout_ms: 0 },
        );
        device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_FREEZE,
                thaw_address.into(),
                Vec::new(),
            )
            .expect("thawing process");
        assert!(receiver.proc.lock().has_runnable_commands());

        device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_GET_FROZEN_INFO,
                frozen_status_info_address.into(),
                Vec::new(),
            )
            .expect("BINDER_GET_FROZEN_INFO ioctl after thaw");
        let read_frozen_status_info = receiver
            .proc
            .get_memory_accessor(current_task, None)
            .read_object(UserRef::<binder_frozen_status_info>::new(frozen_status_info_address))
            .expect("read returned binder frozen status");
        assert_eq!(read_frozen_status_info.sync_recv, 2);
        assert_eq!(read_frozen_status_info.async_recv, 0);

        assert_eq!(
            device.ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_FREEZE,
                nonblocking_freeze_address.into(),
                Vec::new(),
            ),
            Err(errno!(EAGAIN))
        );

        // Dequeue the first promoted `Command::OnewayTransaction` and free its buffer. The
        // second buffered oneway transaction in `object.oneway_transactions` is scheduled onto
        // `command_queue` and keeps `BINDER_FREEZE(enable=1)` returning `EAGAIN` until its
        // buffer is also freed.
        for i in 0..2 {
            let oneway_buffer_addr = match receiver.proc.lock().command_queue.pop_front() {
                Some(QueuedCommand {
                    command:
                        Command::OnewayTransaction(TransactionData {
                            buffers: TransactionBuffers { data, .. },
                            ..
                        }),
                    ..
                }) => data.address,
                other => panic!("expected Command::OnewayTransaction, got {:?}", other),
            };
            receiver
                .proc
                .handle_free_buffer(oneway_buffer_addr)
                .expect("handle_free_buffer for thawed oneway transaction");

            if i == 0 {
                assert_eq!(
                    device.ioctl(
                        current_task,
                        &receiver.proc,
                        None,
                        uapi::BINDER_FREEZE,
                        nonblocking_freeze_address.into(),
                        Vec::new(),
                    ),
                    Err(errno!(EAGAIN))
                );
            }
        }

        device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_FREEZE,
                nonblocking_freeze_address.into(),
                Vec::new(),
            )
            .expect("freezing process after freeing thawed oneway transaction buffers");
    })
    .await;
}

#[fuchsia::test]
async fn freeze_notification_fires_when_process_frozen() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        // Register an object with the owner.
        let guard = owner
            .proc
            .lock()
            .find_or_register_object(
                &owner.thread,
                LocalBinderObject {
                    weak_ref_addr: UserAddress::from(0x0000000000000001),
                    strong_ref_addr: UserAddress::from(0x0000000000000002),
                },
                BinderObjectFlags::empty(),
            )
            .expect("find_or_register_object");

        // Insert a handle to the object in the client. This also retains a strong reference.
        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        const FREEZE_NOTIFICATION_COOKIE: binder_uintptr_t = 0xAAAAAAAA;

        // Start an in-flight freeze, then thaw, then start a second in-flight freeze. A late
        // `cancel_freeze` from the pre-thaw generation must not cancel the new freeze.
        let stale_gen = owner.proc.freeze_state.lock().begin_freeze();
        {
            let mut owner_state = owner.proc.lock();
            owner.proc.freeze_state.lock().thaw(&owner.proc.weak_self, &mut owner_state);
        }
        let active_gen = owner.proc.freeze_state.lock().begin_freeze();
        {
            let mut owner_state = owner.proc.lock();
            assert!(!owner.proc.freeze_state.lock().cancel_freeze(stale_gen, &mut owner_state));
        }
        assert!(owner.proc.freeze_state.lock().freeze_status.frozen);
        assert_eq!(owner.proc.freeze_state.lock().freezing_count, 1);
        {
            let mut owner_state = owner.proc.lock();
            assert!(!owner.proc.freeze_state.lock().cancel_freeze(active_gen, &mut owner_state));
        }
        assert!(!owner.proc.freeze_state.lock().freeze_status.frozen);
        assert_eq!(owner.proc.freeze_state.lock().freezing_count, 0);

        // Start an in-flight freeze before subscribing. Until `notify_frozen()` commits the
        // freeze, newly registered subscribers must observe `is_frozen: 0`.
        owner.proc.freeze_state.lock().begin_freeze();

        // Register a freeze notification handler.
        client
            .proc
            .handle_request_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("request freeze notification");

        // The client process should acknowledge the request with the committed state (0).
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info { is_frozen: 0, .. }),
                ..
            })
        );

        let pending_notifications =
            owner.proc.freeze_state.lock().notify_frozen(&owner.proc.weak_self);
        for notification in pending_notifications {
            notification.dispatch(current_task.kernel());
        }

        // The client process should have a notification waiting.
        assert_matches!(
            client.proc.lock().command_queue.front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info { is_frozen: 1, .. }),
                ..
            })
        );
    })
    .await;
}

#[fuchsia::test]
async fn freeze_notification_is_cleared_before_process_frozen() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        // Register an object with the owner.
        let guard = owner
            .proc
            .lock()
            .find_or_register_object(
                &owner.thread,
                LocalBinderObject {
                    weak_ref_addr: UserAddress::from(0x0000000000000001),
                    strong_ref_addr: UserAddress::from(0x0000000000000002),
                },
                BinderObjectFlags::empty(),
            )
            .expect("find_or_register_object");

        // Insert a handle to the object in the receiver. This also retains a strong reference.
        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        const FREEZE_NOTIFICATION_COOKIE: binder_uintptr_t = 0xAAAAAAAA;

        // Register a freeze notification handler.
        client
            .proc
            .handle_request_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("request freeze notification");

        // Now clear the freeze notification handler.
        client
            .proc
            .handle_clear_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("clear freeze notification");

        // Check that the pending FrozenBinder was cancelled, leaving only ClearFreezeNotificationDone.
        {
            let queue = &mut client.proc.lock().command_queue;
            assert_eq!(queue.len(), 1);
            assert!(matches!(
                queue.pop_front(),
                Some(QueuedCommand {
                    command: Command::ClearFreezeNotificationDone(FREEZE_NOTIFICATION_COOKIE),
                    ..
                })
            ));
        }

        // Pretend the client thread is waiting for commands, so that it can be scheduled commands.
        let _fake_waiter = {
            let mut state = client.thread.lock();
            state.registration = RegistrationState::Main;
            state.begin_wait()
        };

        owner.proc.freeze_state.lock().freeze(&owner.proc.weak_self);

        // The client thread should have no notification.
        assert!(client.thread.lock().command_queue.is_empty());
        // The client process should have no notification.
        assert!(client.proc.lock().command_queue.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn freeze_notification_is_cleared_after_process_dead() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        // Register an object with the owner.
        let guard = owner
            .proc
            .lock()
            .find_or_register_object(
                &owner.thread,
                LocalBinderObject {
                    weak_ref_addr: UserAddress::from(0x0000000000000001),
                    strong_ref_addr: UserAddress::from(0x0000000000000002),
                },
                BinderObjectFlags::empty(),
            )
            .expect("find_or_register_object");

        // Insert a handle to the object in the receiver. This also retains a strong reference.
        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        const FREEZE_NOTIFICATION_COOKIE: binder_uintptr_t = 0xAAAAAAAA;

        // Register a freeze notification handler.
        client
            .proc
            .handle_request_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("request freeze notification");

        // The client process should acknowledge the request.
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info { is_frozen: 0, .. }),
                ..
            })
        );

        // Now let the owner process die!
        drop(owner);

        // Clear the freeze notification handler. Since the owner is dead,
        // this should quietly succeed and return Ok(()) under our fix.
        client
            .proc
            .handle_clear_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("clear freeze notification on dead process should succeed");

        // Check that the client received the ClearFreezeNotificationDone acknowledgement.
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::ClearFreezeNotificationDone(FREEZE_NOTIFICATION_COOKIE),
                ..
            })
        );
    })
    .await;
}

#[fuchsia::test]
async fn freeze_notification_cleared_while_in_flight_holds_until_done() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        let guard = owner
            .proc
            .lock()
            .find_or_register_object(
                &owner.thread,
                LocalBinderObject {
                    weak_ref_addr: UserAddress::from(0x0000000000000001),
                    strong_ref_addr: UserAddress::from(0x0000000000000002),
                },
                BinderObjectFlags::empty(),
            )
            .expect("find_or_register_object");

        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        const FREEZE_NOTIFICATION_COOKIE: binder_uintptr_t = 0xBBBBBBBB;

        // Register a freeze notification handler.
        client
            .proc
            .handle_request_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("request freeze notification");

        // Dequeue the notification, simulating it being dispatched to userspace.
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info { is_frozen: 0, .. }),
                ..
            })
        );

        // Mark this notification as in-flight.
        client.proc.lock().in_flight_freeze_notifications.insert(FREEZE_NOTIFICATION_COOKIE);

        // Clear the freeze notification while it is in flight.
        client
            .proc
            .handle_clear_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("clear freeze notification while in flight");

        // The ClearFreezeNotificationDone command should NOT be enqueued yet.
        assert!(client.proc.lock().command_queue.is_empty());

        // Acknowledge the freeze notification.
        client.proc.handle_freeze_notification_done(FREEZE_NOTIFICATION_COOKIE);

        // Now the ClearFreezeNotificationDone command should be in the queue.
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::ClearFreezeNotificationDone(FREEZE_NOTIFICATION_COOKIE),
                ..
            })
        );
    })
    .await;
}

fn assert_freeze_notification_enqueues_on_available_thread(
    current_task: &CurrentTask,
    freeze_before_subscribe: bool,
    cookie: binder_uintptr_t,
) -> (BinderDevice, BinderProcessFixture, BinderProcessFixture, Handle) {
    let device = BinderDevice::default();
    let owner = BinderProcessFixture::new(current_task, &device);
    let client = BinderProcessFixture::new(current_task, &device);

    let guard = owner
        .proc
        .lock()
        .find_or_register_object(
            &owner.thread,
            LocalBinderObject {
                weak_ref_addr: UserAddress::from(0x0000000000000001),
                strong_ref_addr: UserAddress::from(0x0000000000000002),
            },
            BinderObjectFlags::empty(),
        )
        .expect("find_or_register_object");

    let handle = client
        .proc
        .lock()
        .handles
        .insert_for_transaction(guard, &mut RefCountActions::default_released());

    if freeze_before_subscribe {
        owner.proc.freeze_state.lock().freeze(&owner.proc.weak_self);
    }

    let thread_poll_waiter = Waiter::new();
    let _thread_poll_canceler = client.thread.lock().command_queue.wait_async_fd_events(
        &thread_poll_waiter,
        FdEvents::POLLIN,
        EventHandler::None,
    );
    let process_poll_waiter = Waiter::new();
    let _process_poll_canceler = client.proc.process_waiters.wait_async_fd_events(
        &process_poll_waiter,
        FdEvents::POLLIN,
        EventHandler::None,
    );

    let wait_guard = {
        let mut state = client.thread.lock();
        state.registration = RegistrationState::Main;
        state.begin_wait()
    };

    client
        .proc
        .handle_request_freeze_notification(handle, cookie)
        .expect("request freeze notification");

    assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
    assert_eq!(thread_poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
    assert_eq!(
        process_poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
        Err(errno!(ETIMEDOUT))
    );
    assert!(client.proc.lock().command_queue.is_empty());
    let expected_is_frozen = if freeze_before_subscribe { 1 } else { 0 };
    assert_matches!(
        client.thread.lock().command_queue.front(),
        Some(QueuedCommand {
            command: Command::FrozenBinder(binder_frozen_state_info {
                cookie: queued_cookie,
                is_frozen,
                ..
            }),
            ..
        }) if *queued_cookie == cookie && *is_frozen == expected_is_frozen
    );

    (device, owner, client, handle)
}

#[fuchsia::test]
async fn freeze_notification_enqueues_on_available_thread_and_clears() {
    spawn_kernel_and_run(async |current_task| {
        const FREEZE_NOTIFICATION_COOKIE: binder_uintptr_t = 0xCCCCCCCC;
        let (_device, _owner, client, handle) =
            assert_freeze_notification_enqueues_on_available_thread(
                current_task,
                false,
                FREEZE_NOTIFICATION_COOKIE,
            );

        // Clearing before the thread reads must purge the thread's queue and emit
        // ClearFreezeNotificationDone.
        client
            .proc
            .handle_clear_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("clear freeze notification");
        assert!(client.thread.lock().command_queue.is_empty());
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::ClearFreezeNotificationDone(FREEZE_NOTIFICATION_COOKIE),
                ..
            })
        );
    })
    .await;
}

#[fuchsia::test]
async fn freeze_notification_when_already_frozen_enqueues_on_available_thread() {
    spawn_kernel_and_run(async |current_task| {
        const FREEZE_NOTIFICATION_COOKIE: binder_uintptr_t = 0xDDDDDDDD;
        // Bind `device` first so `owner` and `client` drop before `device` releases `procs`.
        let (_device, _owner, _client, _handle) =
            assert_freeze_notification_enqueues_on_available_thread(
                current_task,
                true,
                FREEZE_NOTIFICATION_COOKIE,
            );
    })
    .await;
}

#[fuchsia::test]
async fn pending_freeze_notification_skips_superseded_and_cleared() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        let guard = owner
            .proc
            .lock()
            .find_or_register_object(
                &owner.thread,
                LocalBinderObject {
                    weak_ref_addr: UserAddress::from(0x0000000000000001),
                    strong_ref_addr: UserAddress::from(0x0000000000000002),
                },
                BinderObjectFlags::empty(),
            )
            .expect("find_or_register_object");

        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        const FREEZE_NOTIFICATION_COOKIE: binder_uintptr_t = 0xEEEEEEEE;
        client
            .proc
            .handle_request_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("request freeze notification");
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info { is_frozen: 0, .. }),
                ..
            })
        );

        // Capture freeze notifications, then supersede with a thaw before dispatching.
        let stale_freeze = owner.proc.freeze_state.lock().freeze(&owner.proc.weak_self);
        let (thaw_notifications, _) = {
            let mut owner_state = owner.proc.lock();
            owner.proc.freeze_state.lock().thaw(&owner.proc.weak_self, &mut owner_state)
        };
        for notification in stale_freeze {
            notification.dispatch(current_task.kernel());
        }
        assert!(client.proc.lock().command_queue.is_empty());

        for notification in thaw_notifications {
            notification.dispatch(current_task.kernel());
        }
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info { is_frozen: 0, .. }),
                ..
            })
        );

        // Capture another freeze notification, then clear before dispatching.
        let cleared_freeze = owner.proc.freeze_state.lock().freeze(&owner.proc.weak_self);
        client
            .proc
            .handle_clear_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("clear freeze notification");
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::ClearFreezeNotificationDone(FREEZE_NOTIFICATION_COOKIE),
                ..
            })
        );
        for notification in cleared_freeze {
            notification.dispatch(current_task.kernel());
        }
        assert!(client.proc.lock().command_queue.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn pending_freeze_notification_skips_cleared_and_resubscribed() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        let guard = owner
            .proc
            .lock()
            .find_or_register_object(
                &owner.thread,
                LocalBinderObject {
                    weak_ref_addr: UserAddress::from(0x0000000000000001),
                    strong_ref_addr: UserAddress::from(0x0000000000000002),
                },
                BinderObjectFlags::empty(),
            )
            .expect("find_or_register_object");

        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        const FREEZE_NOTIFICATION_COOKIE: binder_uintptr_t = 0xEFEFEFEF;
        client
            .proc
            .handle_request_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("request freeze notification");
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info { is_frozen: 0, .. }),
                ..
            })
        );

        // Capture freeze notifications, then clear and immediately re-subscribe with the same
        // `(handle, cookie)` before dispatching. `state_seq` is unchanged, so only the
        // per-subscription ID prevents the stale pre-clear notification from matching.
        let stale_freeze = owner.proc.freeze_state.lock().freeze(&owner.proc.weak_self);
        client
            .proc
            .handle_clear_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("clear freeze notification");
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::ClearFreezeNotificationDone(FREEZE_NOTIFICATION_COOKIE),
                ..
            })
        );
        client
            .proc
            .handle_request_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("re-request freeze notification");
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info { is_frozen: 1, .. }),
                ..
            })
        );

        for notification in stale_freeze {
            notification.dispatch(current_task.kernel());
        }
        assert!(client.proc.lock().command_queue.is_empty());

        // Subsequent transitions notify the new subscription normally.
        let (thaw_notifications, _) = {
            let mut owner_state = owner.proc.lock();
            owner.proc.freeze_state.lock().thaw(&owner.proc.weak_self, &mut owner_state)
        };
        for notification in thaw_notifications {
            notification.dispatch(current_task.kernel());
        }
        assert_matches!(
            client.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info { is_frozen: 0, .. }),
                ..
            })
        );
    })
    .await;
}

#[fuchsia::test]
async fn freeze_and_thaw_pid_with_more_than_16_binders() {
    spawn_kernel_and_run(async |current_task| {
        const NUM_BINDER_PROCS: usize = 20;
        const FREEZE_NOTIFICATION_COOKIE: binder_uintptr_t = 0xF0F0F0F0;

        let device = BinderDevice::default();
        let caller = BinderProcessFixture::new_current(current_task, &device);
        let target_task = create_task(current_task.kernel(), "target");
        let target_procs: Vec<BinderProcessFixture> = (0..NUM_BINDER_PROCS)
            .map(|_| BinderProcessFixture::new_current_without_shared_memory(&target_task, &device))
            .collect();

        let last_target = target_procs.last().expect("non-empty target_procs");
        mmap_shared_memory(&device, &target_task, &last_target.proc);

        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&last_target.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = caller
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        caller
            .proc
            .handle_request_freeze_notification(handle, FREEZE_NOTIFICATION_COOKIE)
            .expect("request freeze notification");
        assert_matches!(
            caller.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info {
                    cookie: FREEZE_NOTIFICATION_COOKIE,
                    is_frozen: 0,
                    ..
                }),
                ..
            })
        );

        // Queue a pending oneway transaction on one of the >16 BinderProcess instances to
        // exercise the timeout wait and rollback path across all instances.
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 1,
                flags: transaction_flags_TF_ONE_WAY,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(&caller.context(current_task), &mut Vec::new(), transaction)
            .expect("handle_transaction");

        let freeze_with_timeout_addr = map_object_anywhere(
            current_task,
            &binder_freeze_info { pid: target_task.pid.id as u32, enable: 1, timeout_ms: 1 },
        );
        assert_eq!(
            device.ioctl(
                current_task,
                &caller.proc,
                None,
                uapi::BINDER_FREEZE,
                freeze_with_timeout_addr.into(),
                Vec::new(),
            ),
            Err(errno!(EAGAIN))
        );
        for target in &target_procs {
            let freeze_state = target.proc.freeze_state.lock();
            assert!(!freeze_state.freeze_status.frozen);
            assert!(!freeze_state.committed_frozen);
            assert_eq!(freeze_state.freezing_count, 0);
        }
        assert!(caller.proc.lock().command_queue.is_empty());

        // Drain the pending oneway transaction, then freeze and thaw all >16 BinderProcess
        // instances for the PID.
        let buffer_addr = match last_target.proc.lock().command_queue.pop_front() {
            Some(QueuedCommand { command: Command::OnewayTransaction(data), .. }) => {
                data.buffers.data.address
            }
            other => panic!("expected OnewayTransaction, got {other:?}"),
        };
        last_target.proc.handle_free_buffer(buffer_addr).expect("free buffer");

        let freeze_addr = map_object_anywhere(
            current_task,
            &binder_freeze_info { pid: target_task.pid.id as u32, enable: 1, timeout_ms: 0 },
        );
        device
            .ioctl(
                current_task,
                &caller.proc,
                None,
                uapi::BINDER_FREEZE,
                freeze_addr.into(),
                Vec::new(),
            )
            .expect("BINDER_FREEZE enable=1 with >16 binders");
        for target in &target_procs {
            let freeze_state = target.proc.freeze_state.lock();
            assert!(freeze_state.freeze_status.frozen);
            assert!(freeze_state.committed_frozen);
        }
        assert_matches!(
            caller.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info {
                    cookie: FREEZE_NOTIFICATION_COOKIE,
                    is_frozen: 1,
                    ..
                }),
                ..
            })
        );

        let thaw_addr = map_object_anywhere(
            current_task,
            &binder_freeze_info { pid: target_task.pid.id as u32, enable: 0, timeout_ms: 0 },
        );
        device
            .ioctl(
                current_task,
                &caller.proc,
                None,
                uapi::BINDER_FREEZE,
                thaw_addr.into(),
                Vec::new(),
            )
            .expect("BINDER_FREEZE enable=0 with >16 binders");
        for target in &target_procs {
            let freeze_state = target.proc.freeze_state.lock();
            assert!(!freeze_state.freeze_status.frozen);
            assert!(!freeze_state.committed_frozen);
        }
        assert_matches!(
            caller.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::FrozenBinder(binder_frozen_state_info {
                    cookie: FREEZE_NOTIFICATION_COOKIE,
                    is_frozen: 0,
                    ..
                }),
                ..
            })
        );

        drop(target_procs);
        drop(caller);
        target_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn binder_connection_close_invalidates_cached_proc() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let binder_fd = open_binder_fd(&current_task, &device);
        let binder_connection =
            binder_fd.downcast_file::<BinderConnection>().expect("must be a BinderConnection");

        // Keep an extra OwnedRef<BinderProcess> alive across `close()` so `WeakRef::re_own()`
        // would still succeed if `closed` were not checked.
        let kept_proc = binder_connection.proc().expect("proc before close");
        binder_connection.close(current_task.kernel());

        assert_eq!(binder_connection.proc().unwrap_err(), errno!(ENOENT));
        assert!(kept_proc.lock().closed);

        kept_proc.release(current_task.kernel());
    })
    .await;
}

#[fuchsia::test]
async fn find_or_register_thread_rejects_mismatched_pid() {
    spawn_kernel_and_run(async |current_task| {
        let kernel = current_task.kernel();
        let device = BinderDevice::default();
        let binder_fd = open_binder_fd(&current_task, &device);
        let binder_connection =
            binder_fd.downcast_file::<BinderConnection>().expect("must be a BinderConnection");
        let binder_proc = binder_connection.proc().expect("proc");

        assert!(binder_proc.thread_pool.lock().is_empty());

        let foreign_task = create_task(kernel, "foreign");
        assert_eq!(
            binder_proc.find_or_register_thread(&foreign_task.task).unwrap_err(),
            errno!(EINVAL)
        );
        assert!(binder_proc.thread_pool.lock().is_empty());

        let sibling_task = clone_sibling_task(current_task);
        let sibling_thread = binder_proc
            .find_or_register_thread(&sibling_task.task)
            .expect("sibling thread in owning process must register");
        assert!(binder_proc.thread_pool.lock().contains_key(&sibling_task.tid));
        assert!(!binder_proc.thread_pool.lock().contains_key(&foreign_task.tid));

        sibling_thread.release(kernel);
        binder_proc.unregister_thread(kernel, &sibling_task.tid);
        binder_proc.release(kernel);
        sibling_task.write().set_exiting(ExitStatus::Exit(0));
        foreign_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn cross_process_thread_bound_ioctls_fail_with_einval() {
    spawn_kernel_and_run(async |current_task| {
        let kernel = current_task.kernel();
        let device = BinderDevice::default();
        let owner_task = create_task(kernel, "owner");
        let binder_fd = open_binder_fd(&owner_task, &device);
        let binder_connection =
            binder_fd.downcast_file::<BinderConnection>().expect("must be a BinderConnection");
        let binder_proc = binder_connection.proc().expect("proc");

        // `current_task` belongs to a different process than `owner_task`.
        let write_read_addr = map_object_anywhere(current_task, &binder_write_read::default());
        let extended_error_addr =
            map_object_anywhere(current_task, &binder_extended_error::default());
        let ctx_mgr_ext_addr = map_memory(
            current_task,
            UserAddress::default(),
            std::mem::size_of::<flat_binder_object>() as u64,
        );
        let max_threads_addr = map_object_anywhere(current_task, &4u32);

        for (request, arg) in [
            (uapi::BINDER_WRITE_READ, write_read_addr.into()),
            (uapi::BINDER_GET_EXTENDED_ERROR, extended_error_addr.into()),
            (uapi::BINDER_SET_CONTEXT_MGR, UserAddress::NULL.into()),
            (uapi::BINDER_SET_CONTEXT_MGR_EXT, ctx_mgr_ext_addr.into()),
            (uapi::BINDER_SET_MAX_THREADS, max_threads_addr.into()),
            (uapi::BINDER_ENABLE_ONEWAY_SPAM_DETECTION, UserAddress::NULL.into()),
            (uapi::BINDER_THREAD_EXIT, UserAddress::NULL.into()),
        ] {
            assert_eq!(
                binder_fd.ioctl(current_task, request, arg),
                Err(errno!(EINVAL)),
                "expected EINVAL for cross-process thread-bound ioctl 0x{request:08x}"
            );
            assert!(
                binder_proc.thread_pool.lock().is_empty(),
                "cross-process ioctl 0x{request:08x} must not register a foreign thread"
            );
        }

        // Verify no side effects occurred from the rejected ioctls.
        assert_eq!(binder_proc.lock().max_thread_count, 0);
        assert!(device.get_context_manager(current_task).is_err());

        // Sibling threads in the owning process remain permitted to issue thread-bound ioctls.
        let own_binder_fd = open_binder_fd(current_task, &device);
        let own_binder_connection =
            own_binder_fd.downcast_file::<BinderConnection>().expect("must be a BinderConnection");
        let own_binder_proc = own_binder_connection.proc().expect("own proc");
        let sibling_task = clone_sibling_task(current_task);
        assert_eq!(
            own_binder_fd.ioctl(
                &sibling_task,
                uapi::BINDER_SET_MAX_THREADS,
                max_threads_addr.into()
            ),
            Ok(SUCCESS)
        );
        assert_eq!(own_binder_proc.lock().max_thread_count, 4);
        assert_eq!(
            own_binder_fd.ioctl(
                &sibling_task,
                uapi::BINDER_GET_EXTENDED_ERROR,
                extended_error_addr.into()
            ),
            Ok(SUCCESS)
        );
        assert_eq!(
            own_binder_fd.ioctl(
                &sibling_task,
                uapi::BINDER_ENABLE_ONEWAY_SPAM_DETECTION,
                UserAddress::NULL.into()
            ),
            Ok(SUCCESS)
        );
        assert!(own_binder_proc.thread_pool.lock().contains_key(&sibling_task.tid));
        assert_eq!(
            own_binder_fd.ioctl(&sibling_task, uapi::BINDER_THREAD_EXIT, UserAddress::NULL.into()),
            Ok(SUCCESS)
        );
        assert!(!own_binder_proc.thread_pool.lock().contains_key(&sibling_task.tid));

        own_binder_proc.release(kernel);
        binder_proc.release(kernel);
        sibling_task.write().set_exiting(ExitStatus::Exit(0));
        owner_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn cross_process_non_thread_ioctls_succeed_without_registering_thread() {
    spawn_kernel_and_run(async |current_task| {
        let kernel = current_task.kernel();
        let device = BinderDevice::default();
        let owner_task = create_task(kernel, "owner");
        let binder_fd = open_binder_fd(&owner_task, &device);
        let binder_connection =
            binder_fd.downcast_file::<BinderConnection>().expect("must be a BinderConnection");
        let binder_proc = binder_connection.proc().expect("proc");
        let owner_pid = binder_proc.key.id as u32;

        // `current_task` belongs to a different process than `owner_task`.
        // BINDER_VERSION succeeds cross-process without registering a foreign thread.
        let version_addr = map_object_anywhere(current_task, &binder_version::default());
        assert_eq!(
            binder_fd.ioctl(current_task, uapi::BINDER_VERSION, version_addr.into()),
            Ok(SUCCESS)
        );
        let version: binder_version =
            current_task.read_object(UserRef::new(version_addr)).expect("read binder_version");
        assert_eq!(version.protocol_version, BINDER_CURRENT_PROTOCOL_VERSION as i32);
        assert!(binder_proc.thread_pool.lock().is_empty());

        // BINDER_FREEZE (freeze + thaw) and BINDER_GET_FROZEN_INFO succeed cross-process without
        // registering a foreign thread.
        let freeze_addr = map_object_anywhere(
            current_task,
            &binder_freeze_info { pid: owner_pid, enable: 1, timeout_ms: 0 },
        );
        assert_eq!(
            binder_fd.ioctl(current_task, uapi::BINDER_FREEZE, freeze_addr.into()),
            Ok(SUCCESS)
        );
        assert!(binder_proc.freeze_state.lock().freeze_status.frozen);
        assert!(binder_proc.thread_pool.lock().is_empty());

        let frozen_info_addr = map_object_anywhere(
            current_task,
            &binder_frozen_status_info { pid: owner_pid, sync_recv: 0, async_recv: 0 },
        );
        assert_eq!(
            binder_fd.ioctl(current_task, uapi::BINDER_GET_FROZEN_INFO, frozen_info_addr.into()),
            Ok(SUCCESS)
        );
        assert!(binder_proc.thread_pool.lock().is_empty());

        let thaw_addr = map_object_anywhere(
            current_task,
            &binder_freeze_info { pid: owner_pid, enable: 0, timeout_ms: 0 },
        );
        assert_eq!(
            binder_fd.ioctl(current_task, uapi::BINDER_FREEZE, thaw_addr.into()),
            Ok(SUCCESS)
        );
        assert!(!binder_proc.freeze_state.lock().freeze_status.frozen);
        assert!(binder_proc.thread_pool.lock().is_empty());

        // BINDER_GET_NODE_DEBUG_INFO runs before thread lookup and returns EOPNOTSUPP (not EINVAL)
        // without registering a foreign thread.
        assert_eq!(
            binder_fd.ioctl(
                current_task,
                uapi::BINDER_GET_NODE_DEBUG_INFO,
                UserAddress::NULL.into()
            ),
            Err(errno!(EOPNOTSUPP))
        );
        assert!(binder_proc.thread_pool.lock().is_empty());

        // BINDER_GET_NODE_INFO_FOR_REF runs before thread lookup: returns EPERM when the binder
        // process is not the context manager, and succeeds once it is registered as context
        // manager, without registering a foreign thread.
        let object_owner = BinderProcessFixture::new(current_task, &device);
        let (_, guard) = register_binder_object(
            &object_owner.proc,
            UserAddress::const_from(0x10),
            UserAddress::const_from(0x11),
        );
        let handle = binder_proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());
        let node_info_addr = map_object_anywhere(
            current_task,
            &binder_node_info_for_ref { handle: u32::from(handle), ..Default::default() },
        );
        assert_eq!(
            binder_fd.ioctl(
                current_task,
                uapi::BINDER_GET_NODE_INFO_FOR_REF,
                node_info_addr.into()
            ),
            Err(errno!(EPERM))
        );
        assert!(binder_proc.thread_pool.lock().is_empty());

        // Register the owning process as context manager, then re-query from `current_task`.
        assert_eq!(
            binder_fd.ioctl(&owner_task, uapi::BINDER_SET_CONTEXT_MGR, UserAddress::NULL.into()),
            Ok(SUCCESS)
        );
        assert_eq!(
            binder_fd.ioctl(
                current_task,
                uapi::BINDER_GET_NODE_INFO_FOR_REF,
                node_info_addr.into()
            ),
            Ok(SUCCESS)
        );
        let node_info: binder_node_info_for_ref = current_task
            .read_object(UserRef::new(node_info_addr))
            .expect("read binder_node_info_for_ref");
        assert_eq!(node_info.strong_count, 1);
        assert!(!binder_proc.thread_pool.lock().contains_key(&current_task.tid));

        binder_proc.release(kernel);
        owner_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn cross_process_poll_and_wait_async_report_pollerr_without_registering_thread() {
    spawn_kernel_and_run(async |current_task| {
        let kernel = current_task.kernel();
        let device = BinderDevice::default();
        let binder_fd = open_binder_fd(&current_task, &device);
        let binder_connection =
            binder_fd.downcast_file::<BinderConnection>().expect("must be a BinderConnection");
        let binder_proc = binder_connection.proc().expect("proc");

        let foreign_task = create_task(kernel, "foreign");
        assert!(binder_proc.thread_pool.lock().is_empty());

        // query_events reports Ok(FdEvents::POLLERR) without registering the foreign thread.
        assert_eq!(binder_fd.query_events(&foreign_task), Ok(FdEvents::POLLERR));
        assert!(binder_proc.thread_pool.lock().is_empty());

        // wait_async returns a fake wait without firing synchronously (wait_async is
        // edge-triggered; callers follow it with query_events) and without registering the
        // foreign thread.
        let waiter = Waiter::new();
        let queue: Arc<LockDepMutex<VecDeque<ReadyItem>, EventHandlerReadyQueueLock>> =
            Default::default();
        let handler = EventHandler::Enqueue {
            key: ReadyItemKey::Usize(1),
            queue: queue.clone(),
            sought_events: FdEvents::all(),
        };
        let canceler = binder_fd.wait_async(
            &foreign_task,
            &waiter,
            FdEvents::POLLIN | FdEvents::POLLERR,
            handler,
        );
        assert!(canceler.is_some());
        assert!(queue.lock().is_empty());
        assert!(binder_proc.thread_pool.lock().is_empty());

        // Cross-process mmap still fails with EINVAL without registering the foreign thread.
        assert_eq!(
            device.mmap(
                &foreign_task,
                &binder_proc,
                DesiredAddress::Any,
                *PAGE_SIZE as usize,
                ProtectionFlags::READ,
                MappingOptions::empty(),
                MappingName::None,
            ),
            Err(errno!(EINVAL))
        );
        assert!(binder_proc.thread_pool.lock().is_empty());

        // The owning process still gets normal poll events and registers its thread.
        assert_eq!(
            binder_fd.query_events(current_task),
            Ok(FdEvents::POLLOUT | FdEvents::POLLWRNORM)
        );
        assert!(binder_proc.thread_pool.lock().contains_key(&current_task.tid));
        assert!(!binder_proc.thread_pool.lock().contains_key(&foreign_task.tid));

        binder_proc.release(kernel);
        foreign_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}
