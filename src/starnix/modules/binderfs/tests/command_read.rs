// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{
    BinderProcessFixture, handle_refcount_operation, handle_refcount_operation_done,
    register_binder_object, send_two_way_transaction,
};
use crate::binder::BinderDevice;
use crate::objects::{
    BinderObjectFlags, FlatBinderObject, Handle, LocalBinderObject, RefCountActions,
    TransactionData,
};
use crate::process::BinderProcess;
use crate::shared_memory::TransactionBuffers;
use crate::thread::{
    BinderThread, Command, QueuedCommand, RegistrationState, TransactionRole, TransactionSender,
    WeakBinderPeer, generate_dead_replies_for_transactions,
};
use assert_matches::assert_matches;
use fidl_fuchsia_starnix_binder as fbinder;
use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt, PAGE_SIZE};
use starnix_core::signals::{SignalInfo, send_standard_signal};
use starnix_core::task::{CurrentTask, EventHandler, Waiter};
use starnix_core::testing::*;
use starnix_core::vfs::buffers::{InputBuffer, OutputBuffer};
use starnix_core::vfs::{
    Anon, FdFlags, FileObject, FileObjectState, FileOps, fileops_impl_nonseekable,
    fileops_impl_noop_sync,
};
use starnix_types::ownership::{Releasable, WeakRef};
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::signals::SIGUSR1;
use starnix_uapi::union::struct_with_union_into_bytes;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    binder_transaction_data, binder_transaction_data__bindgen_ty_2__bindgen_ty_1,
    binder_transaction_data_sg, binder_uintptr_t, binder_write_read, errno,
    transaction_flags_TF_DEFER_COMPLETE, transaction_flags_TF_ONE_WAY, uapi,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use zerocopy::IntoBytes;

/// Returns a command whose serialized size is `Command::MAX_SIZE`: a transaction carrying a
/// security context, which is written as BR_TRANSACTION_SEC_CTX.
fn largest_command(current_task: &CurrentTask, peer: &BinderProcessFixture) -> Command {
    Command::OnewayTransaction(TransactionData {
        peer_pid: Some(peer.proc.key.clone()),
        peer_tid: peer.thread.tid.clone(),
        peer_euid: current_task.current_creds().euid,
        object: FlatBinderObject::Remote { handle: Handle::ContextManager },
        code: 200,
        flags: transaction_flags_TF_ONE_WAY,
        buffers: TransactionBuffers {
            security_context: Some(UserBuffer {
                address: UserAddress::const_from(0x1000),
                length: std::mem::size_of::<binder_uintptr_t>(),
            }),
            ..TransactionBuffers::default()
        },
    })
}

#[fuchsia::test]
async fn command_max_size_is_size_of_largest_command() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new_current(current_task, &device);
        let context = proc.context(current_task);
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let command = largest_command(current_task, &proc);
        assert_eq!(
            command.driver_return_code(),
            uapi::binder_driver_return_protocol_BR_TRANSACTION_SEC_CTX
        );

        // The largest command takes exactly `MAX_SIZE` bytes...
        assert_eq!(
            command.write_to_memory(
                context.memory_accessor,
                &UserBuffer { address: read_buffer_addr, length: Command::MAX_SIZE },
            ),
            Ok(Command::MAX_SIZE)
        );
        // ... and does not fit in fewer.
        assert_eq!(
            command.write_to_memory(
                context.memory_accessor,
                &UserBuffer { address: read_buffer_addr, length: Command::MAX_SIZE - 1 },
            ),
            Err(errno!(ENOMEM))
        );
    })
    .await;
}

#[fuchsia::test]
async fn two_way_transaction_complete_is_read_with_largest_command_if_buffer_fits_it() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        send_two_way_transaction(current_task, &device, &sender, &receiver);

        // Queue the largest possible command after the BR_TRANSACTION_COMPLETE.
        sender.thread.lock().enqueue_command(largest_command(current_task, &receiver).into());

        // The buffer has exactly enough room for BR_TRANSACTION_COMPLETE followed by a command
        // of `MAX_SIZE`, so both are returned by a single read.
        let command_size = std::mem::size_of::<u32>();
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &sender.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: command_size + Command::MAX_SIZE },
            )
            .expect("handle_thread_read");
        assert_eq!(bytes_read, command_size + Command::MAX_SIZE);
        let commands = current_task
            .read_objects_to_array::<u32, 2>(UserRef::new(read_buffer_addr))
            .expect("read commands");
        assert_eq!(commands[0], uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_eq!(commands[1], uapi::binder_driver_return_protocol_BR_TRANSACTION_SEC_CTX);
        assert!(sender.thread.lock().command_queue.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn two_way_transaction_complete_is_read_alone_if_buffer_cannot_fit_largest_command() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        send_two_way_transaction(current_task, &device, &sender, &receiver);

        // Drop the receiving process, so that a (small) BR_DEAD_REPLY is queued.
        std::mem::drop(receiver);

        // The buffer is one byte too small for BR_TRANSACTION_COMPLETE followed by a command
        // of `MAX_SIZE`. Even though the queued BR_DEAD_REPLY would fit, the read returns
        // the BR_TRANSACTION_COMPLETE alone: the next command is only dequeued if any
        // command fits, so that it is never lost.
        let command_size = std::mem::size_of::<u32>();
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &sender.context(current_task),
                &UserBuffer {
                    address: read_buffer_addr,
                    length: command_size + Command::MAX_SIZE - 1,
                },
            )
            .expect("handle_thread_read");
        assert_eq!(bytes_read, command_size);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);

        // The BR_DEAD_REPLY is still queued, and returned by the next read.
        assert_matches!(
            sender.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::DeadReply, .. })
        );
        let bytes_read = device
            .handle_thread_read(
                &sender.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read");
        assert_eq!(bytes_read, command_size);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_DEAD_REPLY);
    })
    .await;
}

#[fuchsia::test]
async fn two_way_transaction_complete_is_read_alone_if_buffer_is_small() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        send_two_way_transaction(current_task, &device, &sender, &receiver);

        // The buffer only has room for the BR_TRANSACTION_COMPLETE, so the read returns it
        // without waiting for the reply.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &sender.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: std::mem::size_of::<u32>() },
            )
            .expect("handle_thread_read");
        assert_eq!(bytes_read, std::mem::size_of::<u32>());
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);

        // The transaction is still pending.
        assert_matches!(sender.thread.lock().transactions.last(), Some(TransactionRole::Sender(_)));
    })
    .await;
}

/// Sends a two-way transaction from `sender` to a binder object owned by `receiver`, which
/// reads it.
fn receive_two_way_transaction(
    current_task: &CurrentTask,
    device: &BinderDevice,
    sender: &BinderProcessFixture,
    receiver: &BinderProcessFixture,
) {
    send_two_way_transaction(current_task, device, sender, receiver);
    let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
    device
        .handle_thread_read(
            &receiver.context(current_task),
            &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
        )
        .expect("read transaction");
}

/// Sends a two-way transaction from `sender` to a binder object owned by `receiver`, which
/// reads it and replies to it with `flags`. On return, `receiver`'s thread has the
/// BR_TRANSACTION_COMPLETE of the reply queued.
fn reply_to_two_way_transaction(
    current_task: &CurrentTask,
    device: &BinderDevice,
    sender: &BinderProcessFixture,
    receiver: &BinderProcessFixture,
    flags: u32,
) {
    receive_two_way_transaction(current_task, device, sender, receiver);
    let reply = binder_transaction_data_sg {
        transaction_data: binder_transaction_data {
            code: 42,
            flags,
            ..binder_transaction_data::default()
        },
        buffers_size: 0,
    };
    device
        .handle_reply(&receiver.context(current_task), &mut Vec::new(), reply)
        .expect("handle_reply");
}

#[fuchsia::test]
async fn deferred_transaction_complete_is_read_with_next_command() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        reply_to_two_way_transaction(
            current_task,
            &device,
            &sender,
            &receiver,
            transaction_flags_TF_DEFER_COMPLETE,
        );
        assert_matches!(
            receiver.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::DeferredTransactionComplete, .. })
        );

        // Queue the largest possible command for the receiving process.
        receiver.proc.enqueue_command(largest_command(current_task, &sender).into());

        // The buffer has exactly enough room for BR_TRANSACTION_COMPLETE followed by a command
        // of `MAX_SIZE`, so both are returned by a single read.
        let command_size = std::mem::size_of::<u32>();
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: command_size + Command::MAX_SIZE },
            )
            .expect("handle_thread_read");
        assert_eq!(bytes_read, command_size + Command::MAX_SIZE);
        let commands = current_task
            .read_objects_to_array::<u32, 2>(UserRef::new(read_buffer_addr))
            .expect("read commands");
        assert_eq!(commands[0], uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_eq!(commands[1], uapi::binder_driver_return_protocol_BR_TRANSACTION_SEC_CTX);
        assert!(receiver.thread.lock().command_queue.is_empty());
        assert!(receiver.proc.lock().command_queue.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn deferred_transaction_complete_is_read_alone_if_wait_is_interrupted() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        reply_to_two_way_transaction(
            current_task,
            &device,
            &sender,
            &receiver,
            transaction_flags_TF_DEFER_COMPLETE,
        );

        // No other command is queued, so the read waits for the next command after the
        // BR_TRANSACTION_COMPLETE. As the wait is interrupted by a pending signal, the
        // BR_TRANSACTION_COMPLETE is returned alone rather than lost.
        send_standard_signal(&current_task.task, SignalInfo::kernel(SIGUSR1));
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read");
        assert_eq!(bytes_read, std::mem::size_of::<u32>());
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert!(receiver.thread.lock().command_queue.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn deferred_transaction_complete_is_read_with_spawn_looper() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);

        // The receiving thread is the main thread of a process that may have up to 2 auxiliary
        // threads, and that has already requested one.
        receiver.thread.lock().registration = RegistrationState::Main;
        {
            let mut receiver_proc = receiver.proc.lock();
            receiver_proc.max_thread_count = 2;
            receiver_proc.thread_requested = true;
        }
        reply_to_two_way_transaction(
            current_task,
            &device,
            &sender,
            &receiver,
            transaction_flags_TF_DEFER_COMPLETE,
        );

        // Once the read waits for the next command after the BR_TRANSACTION_COMPLETE, the
        // requested thread registers, so that the process may request another thread, and a
        // oneway transaction wakes up the receiving thread.
        let oneway = QueuedCommand::from(largest_command(current_task, &sender));
        let thread = std::thread::spawn({
            let task = current_task.weak_task();
            let receiver_proc = WeakRef::<BinderProcess>::from(&receiver.proc);

            move || {
                let task = task.upgrade().expect("task");
                while !task.read().is_blocked() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let receiver_proc = receiver_proc.upgrade().expect("receiver_proc");
                {
                    let mut receiver_proc_state = receiver_proc.lock();
                    receiver_proc_state.thread_requested = false;
                    receiver_proc_state.auxiliary_threads_count += 1;
                }
                receiver_proc.enqueue_command(oneway);
            }
        });

        // As the read waits for work, like a read that has not written anything yet, it
        // requests a thread: it returns the BR_TRANSACTION_COMPLETE followed by the
        // BR_SPAWN_LOOPER (4 + 4 bytes).
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 1");
        thread.join().expect("join");
        assert_eq!(bytes_read, 4 + 4);
        let commands = current_task
            .read_objects_to_array::<u32, 2>(UserRef::new(read_buffer_addr))
            .expect("read commands");
        assert_eq!(commands[0], uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_eq!(commands[1], uapi::binder_driver_return_protocol_BR_SPAWN_LOOPER);

        // The next read returns the transaction.
        let bytes_read = device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 2");
        assert_eq!(bytes_read, Command::MAX_SIZE);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_TRANSACTION_SEC_CTX);
    })
    .await;
}

#[fuchsia::test]
async fn deferred_transaction_complete_of_nested_reply_is_read_before_spawn_looper() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);

        // The receiving thread is the main thread of a process that may have up to 2 auxiliary
        // threads, and that has already requested one.
        receiver.thread.lock().registration = RegistrationState::Main;
        {
            let mut receiver_proc = receiver.proc.lock();
            receiver_proc.max_thread_count = 2;
            receiver_proc.thread_requested = true;
        }

        // The receiving thread waits for the reply to its own transaction, and replies with
        // TF_DEFER_COMPLETE to a nested transaction.
        {
            let mut receiver_thread = receiver.thread.lock();
            receiver_thread.transactions.push(TransactionRole::Sender(TransactionSender {
                target_proc: sender.proc.identifier(),
                target_thread: None,
                is_alive: true,
                target_thread_handle: None,
                trace_id: fuchsia_trace::Id::new(),
            }));
            receiver_thread.transactions.push(TransactionRole::Receiver {
                peer: WeakBinderPeer::new(&sender.proc, &sender.thread),
                trace_id: fuchsia_trace::Id::new(),
            });
        }
        let reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 42,
                flags: transaction_flags_TF_DEFER_COMPLETE,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_reply(&receiver.context(current_task), &mut Vec::new(), reply)
            .expect("handle_reply");

        // Once the read waits for the next command after the BR_TRANSACTION_COMPLETE, the
        // requested thread registers, so that the process may request another thread, and
        // the receiving thread's own transaction fails with a BR_DEAD_REPLY.
        let thread = std::thread::spawn({
            let task = current_task.weak_task();
            let receiver_proc = WeakRef::<BinderProcess>::from(&receiver.proc);
            let receiver_thread = WeakRef::<BinderThread>::from(&receiver.thread);
            let sender_identifier = sender.proc.identifier();

            move || {
                let task = task.upgrade().expect("task");
                while !task.read().is_blocked() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                {
                    let receiver_proc = receiver_proc.upgrade().expect("receiver_proc");
                    let mut receiver_proc_state = receiver_proc.lock();
                    receiver_proc_state.thread_requested = false;
                    receiver_proc_state.auxiliary_threads_count += 1;
                }
                let receiver_thread = receiver_thread.upgrade().expect("receiver_thread");
                generate_dead_replies_for_transactions(
                    &mut receiver_thread.lock(),
                    sender_identifier,
                    None,
                );
            }
        });

        // As the read waits for the outcome of the thread's own transaction rather than for
        // work, it returns the BR_TRANSACTION_COMPLETE followed by the BR_DEAD_REPLY (4 + 4
        // bytes), and does not request a thread in between.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 1");
        thread.join().expect("join");
        assert_eq!(bytes_read, 4 + 4);
        let commands = current_task
            .read_objects_to_array::<u32, 2>(UserRef::new(read_buffer_addr))
            .expect("read commands");
        assert_eq!(commands[0], uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_eq!(commands[1], uapi::binder_driver_return_protocol_BR_DEAD_REPLY);
        assert!(receiver.thread.lock().transactions.is_empty());

        // The next read requests the thread (4 bytes).
        let bytes_read = device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 2");
        assert_eq!(bytes_read, 4);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_SPAWN_LOOPER);
    })
    .await;
}

#[fuchsia::test]
async fn deferred_transaction_complete_is_not_deferred_if_write_increments_refcount() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        receive_two_way_transaction(current_task, &device, &sender, &receiver);

        // Give the receiver a handle to a binder object owned by the sender.
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x10);
        let (_, guard) =
            register_binder_object(&sender.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle: u32 = receiver
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released())
            .into();

        // Like libbinder, acquire a strong reference on the handle and reply with
        // TF_DEFER_COMPLETE in a single write.
        let mut write_data = vec![];
        write_data.extend(uapi::binder_driver_command_protocol_BC_ACQUIRE.as_bytes());
        write_data.extend(handle.as_bytes());
        write_data.extend(uapi::binder_driver_command_protocol_BC_REPLY.as_bytes());
        write_data.extend(struct_with_union_into_bytes!(binder_transaction_data {
            target.handle: 0,
            cookie: 0,
            code: 42,
            flags: transaction_flags_TF_DEFER_COMPLETE,
            sender_pid: 0,
            sender_euid: 0,
            data_size: 0,
            offsets_size: 0,
            data.ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1::default(),
        }));
        let write_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        current_task.write_memory(write_buffer_addr, &write_data).expect("write commands");
        let write_read_addr = map_object_anywhere(
            current_task,
            &binder_write_read {
                write_size: write_data.len() as u64,
                write_buffer: write_buffer_addr.ptr() as u64,
                ..binder_write_read::default()
            },
        );
        device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_WRITE_READ,
                write_read_addr.into(),
                Vec::new(),
            )
            .expect("BINDER_WRITE_READ ioctl");

        // The BR_TRANSACTION_COMPLETE is not deferred, so that the write is consumed without
        // waiting for an unrelated command.
        assert_matches!(
            receiver.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::TransactionComplete, .. })
        );
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read");
        assert_eq!(bytes_read, std::mem::size_of::<u32>());
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert!(receiver.thread.lock().command_queue.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn deferred_transaction_complete_is_not_deferred_if_write_increments_refcount_and_fails() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        receive_two_way_transaction(current_task, &device, &sender, &receiver);

        // Give the receiver a handle to a binder object owned by the sender.
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x10);
        let (_, guard) =
            register_binder_object(&sender.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle: u32 = receiver
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released())
            .into();

        // Acquire a strong reference on the handle and reply with TF_DEFER_COMPLETE in a single
        // write, followed by an invalid command.
        let mut write_data = vec![];
        write_data.extend(uapi::binder_driver_command_protocol_BC_ACQUIRE.as_bytes());
        write_data.extend(handle.as_bytes());
        write_data.extend(uapi::binder_driver_command_protocol_BC_REPLY.as_bytes());
        write_data.extend(struct_with_union_into_bytes!(binder_transaction_data {
            target.handle: 0,
            cookie: 0,
            code: 42,
            flags: transaction_flags_TF_DEFER_COMPLETE,
            sender_pid: 0,
            sender_euid: 0,
            data_size: 0,
            offsets_size: 0,
            data.ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1::default(),
        }));
        let consumed_size = write_data.len() as u64;
        write_data.extend(0u32.as_bytes());
        let write_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        current_task.write_memory(write_buffer_addr, &write_data).expect("write commands");
        let write_read_addr = map_object_anywhere(
            current_task,
            &binder_write_read {
                write_size: write_data.len() as u64,
                write_buffer: write_buffer_addr.ptr() as u64,
                ..binder_write_read::default()
            },
        );
        let err = device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_WRITE_READ,
                write_read_addr.into(),
                Vec::new(),
            )
            .expect_err("BINDER_WRITE_READ ioctl");
        assert_eq!(err, errno!(EINVAL));

        // The commands before the invalid one are reported as consumed, so the
        // BR_TRANSACTION_COMPLETE is not deferred either.
        let write_read = current_task
            .read_object(UserRef::<binder_write_read>::new(write_read_addr))
            .expect("read binder_write_read");
        assert_eq!(write_read.write_consumed, consumed_size);
        assert_matches!(
            receiver.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::TransactionComplete, .. })
        );
    })
    .await;
}

#[fuchsia::test]
async fn deferred_transaction_complete_only_notifies_poll_waiters_once_undeferred() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        receive_two_way_transaction(current_task, &device, &sender, &receiver);

        // The receiving thread polls the binder file.
        let poll_waiter = Waiter::new();
        let _poll_wait_canceler = receiver.thread.lock().command_queue.wait_async_fd_events(
            &poll_waiter,
            FdEvents::POLLIN,
            EventHandler::None,
        );

        // A reply sent with TF_DEFER_COMPLETE does not make the binder readable, so the poller
        // is not notified.
        let reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 42,
                flags: transaction_flags_TF_DEFER_COMPLETE,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_reply(&receiver.context(current_task), &mut Vec::new(), reply)
            .expect("handle_reply");
        assert_eq!(
            poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Err(errno!(ETIMEDOUT))
        );

        // Once the BR_TRANSACTION_COMPLETE is not deferred anymore, the binder is readable, and
        // the poller is notified.
        receiver.thread.lock().command_queue.undefer_transaction_complete();
        assert_eq!(poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
    })
    .await;
}

#[fuchsia::test]
async fn deferred_transaction_complete_is_read_before_spawn_looper() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);

        // The receiving thread is the main thread of a process that may have up to 2 auxiliary
        // threads, and that has requested one while the thread receives a transaction.
        receiver.thread.lock().registration = RegistrationState::Main;
        {
            let mut receiver_proc = receiver.proc.lock();
            receiver_proc.max_thread_count = 2;
            receiver_proc.thread_requested = true;
        }
        reply_to_two_way_transaction(
            current_task,
            &device,
            &sender,
            &receiver,
            transaction_flags_TF_DEFER_COMPLETE,
        );

        // The requested thread registers, so that the process may request another thread
        // before the receiving thread reads.
        {
            let mut receiver_proc = receiver.proc.lock();
            receiver_proc.thread_requested = false;
            receiver_proc.auxiliary_threads_count += 1;
        }

        // The deferred BR_TRANSACTION_COMPLETE is read first, then the read requests the thread
        // as it waits for work (4 + 4 bytes).
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read");
        assert_eq!(bytes_read, 4 + 4);
        let commands = current_task
            .read_objects_to_array::<u32, 2>(UserRef::new(read_buffer_addr))
            .expect("read commands");
        assert_eq!(commands[0], uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_eq!(commands[1], uapi::binder_driver_return_protocol_BR_SPAWN_LOOPER);
        assert!(receiver.thread.lock().command_queue.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn two_way_transaction_outcome_is_read_before_spawn_looper_requested_on_entry() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        reply_to_two_way_transaction(current_task, &device, &sender, &receiver, 0);

        // The sending thread is the main thread of a process that may have up to 2 auxiliary
        // threads, and that should request one.
        sender.thread.lock().registration = RegistrationState::Main;
        sender.proc.lock().max_thread_count = 2;
        assert!(sender.proc.lock().should_request_thread(&sender.thread));

        // As the read waits for the outcome of the transaction rather than for work, it
        // returns the BR_TRANSACTION_COMPLETE followed by the BR_REPLY, and does not request a
        // thread first.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &sender.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read");
        assert!(bytes_read > 4 + 4);
        let commands = current_task
            .read_objects_to_array::<u32, 2>(UserRef::new(read_buffer_addr))
            .expect("read commands");
        assert_eq!(commands[0], uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_eq!(commands[1], uapi::binder_driver_return_protocol_BR_REPLY);
        assert!(sender.thread.lock().transactions.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn two_way_transaction_outcome_is_read_before_spawn_looper() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // The sending thread is the main thread of a process that may have up to 2 auxiliary
        // threads, and that has already requested one.
        sender.thread.lock().registration = RegistrationState::Main;
        {
            let mut sender_proc = sender.proc.lock();
            sender_proc.max_thread_count = 2;
            sender_proc.thread_requested = true;
        }
        send_two_way_transaction(current_task, &device, &sender, &receiver);

        // Once the read waits for the outcome of the transaction, after its
        // BR_TRANSACTION_COMPLETE, the requested thread registers, so that the process may
        // request another thread, and the transaction fails with a BR_DEAD_REPLY.
        let thread = std::thread::spawn({
            let task = current_task.weak_task();
            let sender_proc = WeakRef::<BinderProcess>::from(&sender.proc);
            let sender_thread = WeakRef::<BinderThread>::from(&sender.thread);
            let receiver_identifier = receiver.proc.identifier();

            move || {
                let task = task.upgrade().expect("task");
                while !task.read().is_blocked() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                {
                    let sender_proc = sender_proc.upgrade().expect("sender_proc");
                    let mut sender_proc_state = sender_proc.lock();
                    sender_proc_state.thread_requested = false;
                    sender_proc_state.auxiliary_threads_count += 1;
                }
                let sender_thread = sender_thread.upgrade().expect("sender_thread");
                generate_dead_replies_for_transactions(
                    &mut sender_thread.lock(),
                    receiver_identifier,
                    None,
                );
            }
        });

        // The read returns the BR_TRANSACTION_COMPLETE followed by the BR_DEAD_REPLY (4 + 4
        // bytes), and does not request a thread in between.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &sender.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 1");
        thread.join().expect("join");
        assert_eq!(bytes_read, 4 + 4);
        let commands = current_task
            .read_objects_to_array::<u32, 2>(UserRef::new(read_buffer_addr))
            .expect("read commands");
        assert_eq!(commands[0], uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_eq!(commands[1], uapi::binder_driver_return_protocol_BR_DEAD_REPLY);
        assert!(sender.thread.lock().transactions.is_empty());

        // The next read requests the thread (4 bytes).
        assert!(sender.proc.lock().should_request_thread(&sender.thread));
        let bytes_read = device
            .handle_thread_read(
                &sender.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 2");
        assert_eq!(bytes_read, 4);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_SPAWN_LOOPER);
    })
    .await;
}

#[fuchsia::test]
async fn multi_command_batch_read() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new_current(current_task, &device);
        let obj_1 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1000),
            strong_ref_addr: UserAddress::from(0x2000),
        };
        let obj_2 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x3000),
            strong_ref_addr: UserAddress::from(0x4000),
        };
        let obj_3 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x5000),
            strong_ref_addr: UserAddress::from(0x6000),
        };

        // Register live objects so their AcquireRef/IncRef are not lazily cancelled.
        let guard_1 = proc.register_live_object(obj_1);
        let guard_2 = proc.register_live_object(obj_2);

        // Enqueue 3 non-terminal commands: AcquireRef (20 bytes), IncRef (20 bytes), ReleaseRef
        // (20 bytes) followed by 1 terminal command: TransactionComplete (4 bytes).
        proc.thread.lock().enqueue_command(Command::AcquireRef(obj_1).into());
        proc.thread.lock().enqueue_command(Command::IncRef(obj_2).into());
        proc.thread.lock().enqueue_command(Command::ReleaseRef(obj_3).into());
        proc.thread.lock().enqueue_command(Command::TransactionComplete.into());

        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 1");

        // All 3 non-terminal refcount commands should be read in a single handle_thread_read
        // call (20 + 20 + 20 = 60). The terminal TransactionComplete command is preserved for
        // the next read to maintain protocol sync.
        assert_eq!(bytes_read, 20 + 20 + 20);
        assert_eq!(proc.thread.lock().command_queue.len(), 1);

        // The commands are written at consecutive offsets.
        for (offset, expected) in [
            (0usize, uapi::binder_driver_return_protocol_BR_ACQUIRE),
            (20, uapi::binder_driver_return_protocol_BR_INCREFS),
            (40, uapi::binder_driver_return_protocol_BR_RELEASE),
        ] {
            let command: u32 = current_task
                .read_object(UserRef::new((read_buffer_addr + offset).unwrap()))
                .expect("read command");
            assert_eq!(command, expected, "command at offset {offset}");
        }

        // Second read yields TransactionComplete (4 bytes).
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 2");
        assert_eq!(bytes_read, 4);
        assert!(proc.thread.lock().command_queue.is_empty());

        guard_1.release(&mut RefCountActions::default_released());
        guard_2.release(&mut RefCountActions::default_released());
    })
    .await;
}

#[fuchsia::test]
async fn dead_binder_is_terminal() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new_current(current_task, &device);
        let cookie: binder_uintptr_t = 0x12345678;
        let obj_1 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1000),
            strong_ref_addr: UserAddress::from(0x2000),
        };

        let guard = proc.register_live_object(obj_1);

        // Enqueue DeadBinder (12 bytes: 4 byte return protocol + 8 byte cookie) followed by a
        // non-terminal AcquireRef (20 bytes).
        proc.thread.lock().enqueue_command(Command::DeadBinder(cookie).into());
        proc.thread.lock().enqueue_command(Command::AcquireRef(obj_1).into());

        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);

        // DeadBinder is terminal (matches Linux goto done): it ends the batch, even though the
        // next command is not terminal.
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 1");

        assert_eq!(bytes_read, 12);
        assert_eq!(proc.thread.lock().command_queue.len(), 1);

        // Second read returns the AcquireRef (20 bytes).
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 2");

        assert_eq!(bytes_read, 20);
        assert!(proc.thread.lock().command_queue.is_empty());

        guard.release(&mut RefCountActions::default_released());
    })
    .await;
}

#[fuchsia::test]
async fn pending_frozen_not_batched_after_acquire_ref() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new_current(current_task, &device);
        let obj_1 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1000),
            strong_ref_addr: UserAddress::from(0x2000),
        };

        let guard = proc.register_live_object(obj_1);

        // Enqueue AcquireRef (20 bytes) followed by PendingFrozen (4 bytes).
        proc.thread.lock().enqueue_command(Command::AcquireRef(obj_1).into());
        proc.thread.lock().enqueue_command(Command::PendingFrozen.into());

        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);

        // First read returns only AcquireRef (20 bytes) because PendingFrozen is terminal.
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 1");

        assert_eq!(bytes_read, 20);
        assert_eq!(proc.thread.lock().command_queue.len(), 1);

        // Second read returns PendingFrozen (4 bytes).
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 2");

        assert_eq!(bytes_read, 4);
        assert!(proc.thread.lock().command_queue.is_empty());

        guard.release(&mut RefCountActions::default_released());
    })
    .await;
}

#[fuchsia::test]
async fn thread_queue_does_not_pull_from_process_queue_in_same_batch() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new_current(current_task, &device);
        proc.thread.lock().registration = RegistrationState::Main;

        let obj_1 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1000),
            strong_ref_addr: UserAddress::from(0x2000),
        };

        let guard = proc.register_live_object(obj_1);

        // Thread queue has a non-terminal refcount command.
        proc.thread.lock().enqueue_command(Command::AcquireRef(obj_1).into());

        // Process queue has a non-terminal refcount command too, so that only queue isolation
        // (and not `Command::is_terminal`) keeps it out of the batch.
        let obj_2 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x3000),
            strong_ref_addr: UserAddress::from(0x4000),
        };
        proc.proc.lock().command_queue.push_back(Command::ReleaseRef(obj_2).into());

        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);

        // The read should only drain the thread-local command (20 bytes).
        // It MUST NOT pull the command from the process queue in the same batch (matching
        // Linux semantics).
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 1");

        assert_eq!(bytes_read, 20);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_ACQUIRE);
        assert!(proc.thread.lock().command_queue.is_empty());
        assert_eq!(proc.proc.lock().command_queue.len(), 1);

        // Subsequent read from looper thread pulls the command from the process queue.
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 2");

        assert_eq!(bytes_read, 20);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_RELEASE);
        assert!(proc.proc.lock().command_queue.is_empty());

        guard.release(&mut RefCountActions::default_released());
    })
    .await;
}

#[fuchsia::test]
async fn terminal_reply_not_batched_after_acquire_ref() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let task_b = create_task(current_task.kernel(), "task_b");
        let proc_a = BinderProcessFixture::new_current(current_task, &device);
        let proc_b = BinderProcessFixture::new_current(&task_b, &device);

        let trace_id = fuchsia_trace::Id::new();
        let obj_1 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1000),
            strong_ref_addr: UserAddress::from(0x2000),
        };

        let guard = proc_a.register_live_object(obj_1);

        {
            let mut thread_a = proc_a.thread.lock();
            thread_a.transactions.push(TransactionRole::Sender(TransactionSender {
                target_proc: proc_b.proc.identifier(),
                target_thread: Some(proc_b.thread.tid.clone()),
                is_alive: true,
                target_thread_handle: Some(proc_b.thread.thread.clone()),
                trace_id,
            }));
            // Thread A has an AcquireRef in its command queue.
            thread_a.enqueue_command(Command::AcquireRef(obj_1).into());
        }

        // Proc B sends reply to Proc A's transaction.
        {
            proc_b.thread.lock().transactions.push(TransactionRole::Receiver {
                peer: WeakBinderPeer::new(&proc_a.proc, &proc_a.thread),
                trace_id,
            });
        }
        let reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 42,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_reply(&proc_b.context(&task_b), &mut Vec::new(), reply)
            .expect("handle_reply");

        // Thread A's command_queue now has [AcquireRef (20 bytes), Reply (68 bytes)].
        // The first read MUST return only AcquireRef (20 bytes) so userspace can process
        // BC_ACQUIRE_DONE before consuming the reply, preventing outAvail write suppression.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &proc_a.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("proc_a handle_thread_read 1");

        assert_eq!(bytes_read, 20);
        assert_eq!(proc_a.thread.lock().command_queue.len(), 1);

        // Second read returns the Reply (68 bytes).
        let bytes_read = device
            .handle_thread_read(
                &proc_a.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("proc_a handle_thread_read 2");

        assert_eq!(bytes_read, 68);
        assert!(proc_a.thread.lock().transactions.is_empty());
        assert!(proc_a.thread.lock().command_queue.is_empty());

        guard.release(&mut RefCountActions::default_released());
    })
    .await;
}

#[fuchsia::test]
async fn two_way_transaction_complete_not_batched_after_acquire_ref() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let task_b = create_task(current_task.kernel(), "task_b");
        let proc_a = BinderProcessFixture::new_current(current_task, &device);
        let proc_b = BinderProcessFixture::new_current(&task_b, &device);

        let trace_id = fuchsia_trace::Id::new();
        let obj_1 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1000),
            strong_ref_addr: UserAddress::from(0x2000),
        };

        let guard = proc_a.register_live_object(obj_1);

        {
            // Thread A has an AcquireRef in its command queue, followed by the
            // TwoWayTransactionComplete of the transaction it sends to proc_b.
            let mut thread_a = proc_a.thread.lock();
            thread_a.enqueue_command(Command::AcquireRef(obj_1).into());
            thread_a
                .enqueue_command(QueuedCommand::new(Command::TwoWayTransactionComplete, trace_id));
            thread_a.transactions.push(TransactionRole::Sender(TransactionSender {
                target_proc: proc_b.proc.identifier(),
                target_thread: Some(proc_b.thread.tid.clone()),
                is_alive: true,
                target_thread_handle: Some(proc_b.thread.thread.clone()),
                trace_id,
            }));
        }

        // Proc B sends reply to Proc A's transaction.
        {
            proc_b.thread.lock().transactions.push(TransactionRole::Receiver {
                peer: WeakBinderPeer::new(&proc_a.proc, &proc_a.thread),
                trace_id,
            });
        }
        let reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 42,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_reply(&proc_b.context(&task_b), &mut Vec::new(), reply)
            .expect("handle_reply");

        // Thread A's command_queue now has [AcquireRef, TwoWayTransactionComplete, Reply].
        // The first read returns only the AcquireRef (20 bytes): TwoWayTransactionComplete is
        // terminal, so it is not batched after it.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &proc_a.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("proc_a handle_thread_read 1");
        assert_eq!(bytes_read, 20);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_ACQUIRE);
        assert_eq!(proc_a.thread.lock().command_queue.len(), 2);

        // The second read returns BR_TRANSACTION_COMPLETE followed by BR_REPLY (4 + 68 bytes).
        let bytes_read = device
            .handle_thread_read(
                &proc_a.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("proc_a handle_thread_read 2");
        assert_eq!(bytes_read, 4 + 68);
        let commands = current_task
            .read_objects_to_array::<u32, 2>(UserRef::new(read_buffer_addr))
            .expect("read commands");
        assert_eq!(commands[0], uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_eq!(commands[1], uapi::binder_driver_return_protocol_BR_REPLY);
        assert!(proc_a.thread.lock().transactions.is_empty());
        assert!(proc_a.thread.lock().command_queue.is_empty());

        guard.release(&mut RefCountActions::default_released());
    })
    .await;
}

#[fuchsia::test]
async fn multi_command_read_insufficient_buffer_retains_command() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new_current(current_task, &device);
        let obj_1 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1000),
            strong_ref_addr: UserAddress::from(0x2000),
        };
        let obj_2 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x3000),
            strong_ref_addr: UserAddress::from(0x4000),
        };

        let guard_1 = proc.register_live_object(obj_1);
        let guard_2 = proc.register_live_object(obj_2);

        // Enqueue 2 commands: AcquireRef (20 bytes) and IncRef (20 bytes).
        proc.thread.lock().enqueue_command(Command::AcquireRef(obj_1).into());
        proc.thread.lock().enqueue_command(Command::IncRef(obj_2).into());

        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);

        // 1. A read with buffer smaller than required size of first command (10 < 20)
        // must fail with ENOMEM and retain the command in the queue.
        let err = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: 10 },
            )
            .expect_err("should fail with ENOMEM");
        assert_eq!(err, errno!(ENOMEM));

        // Verify queue is untouched.
        assert_eq!(proc.thread.lock().command_queue.len(), 2);

        // 2. A read with 30 bytes buffer should drain the first 20-byte command (AcquireRef)
        // and stop before the second 20-byte command (IncRef) without dropping it.
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: 30 },
            )
            .expect("handle_thread_read");
        assert_eq!(bytes_read, 20);

        // IncRef should still be in the queue.
        assert_eq!(proc.thread.lock().command_queue.len(), 1);

        // 3. Next read drains the remaining IncRef.
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: 30 },
            )
            .expect("handle_thread_read 2");
        assert_eq!(bytes_read, 20);
        assert!(proc.thread.lock().command_queue.is_empty());

        guard_1.release(&mut RefCountActions::default_released());
        guard_2.release(&mut RefCountActions::default_released());
    })
    .await;
}

/// Registers `local` in `owner` and sends a strong reference to it to `client`, which queues
/// an `AcquireRef` on `owner`'s thread, and then makes `client` drop that reference before
/// `owner` reads the `AcquireRef`, so that `handle_thread_read` lazily cancels it.
///
/// If `with_pending_decref`, `client` also takes a weak reference, acknowledged by `owner`,
/// and drops it, so that cancelling the `AcquireRef` unblocks a deferred `DecRef`.
fn queue_transient_acquire_ref(
    owner: &BinderProcessFixture,
    client: &BinderProcessFixture,
    local: LocalBinderObject,
    with_pending_decref: bool,
) {
    let guard = owner
        .proc
        .lock()
        .find_or_register_object(&owner.thread, local, BinderObjectFlags::empty())
        .expect("find_or_register_object");
    let handle = client
        .proc
        .lock()
        .handles
        .insert_for_transaction(guard, &mut RefCountActions::default_released());
    if with_pending_decref {
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_INCREFS,
            handle,
        )
        .expect("BC_INCREFS");
        assert_matches!(
            owner.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::IncRef(o), .. }) if o == local
        );
        handle_refcount_operation_done(
            &owner.proc,
            starnix_uapi::binder_driver_command_protocol_BC_INCREFS_DONE,
            local,
        )
        .expect("BC_INCREFS_DONE");
    }
    handle_refcount_operation(
        &client.proc,
        starnix_uapi::binder_driver_command_protocol_BC_RELEASE,
        handle,
    )
    .expect("BC_RELEASE");
    if with_pending_decref {
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_DECREFS,
            handle,
        )
        .expect("BC_DECREFS");
    }
}

#[fuchsia::test]
async fn multi_command_read_transient_acquire_ref_cancelled_mid_batch() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new_current(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);
        let live_obj = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1000),
            strong_ref_addr: UserAddress::from(0x2000),
        };
        let transient_obj_1 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x5000),
            strong_ref_addr: UserAddress::from(0x6000),
        };
        let transient_obj_2 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x7000),
            strong_ref_addr: UserAddress::from(0x8000),
        };

        // The thread queue has the AcquireRef of a live object, followed by a transient
        // AcquireRef whose cancellation unblocks a DecRef, and by a transient AcquireRef whose
        // cancellation writes nothing.
        let guard = owner.register_live_object(live_obj);
        owner.thread.lock().enqueue_command(Command::AcquireRef(live_obj).into());
        queue_transient_acquire_ref(&owner, &client, transient_obj_1, true);
        queue_transient_acquire_ref(&owner, &client, transient_obj_2, false);

        // The process queue has a non-terminal refcount command, so that only queue isolation
        // (and not `Command::is_terminal`) keeps it out of the batch.
        let proc_obj = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x3000),
            strong_ref_addr: UserAddress::from(0x4000),
        };
        owner.proc.lock().command_queue.push_back(Command::ReleaseRef(proc_obj).into());

        // The read returns the BR_ACQUIRE of the live object, followed by the BR_DECREFS that
        // replaces the first transient AcquireRef (20 + 20 bytes). The second transient
        // AcquireRef is cancelled without writing anything, but thread-local work has already
        // been read, so the process queue is not read in the same batch.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &owner.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 1");
        assert_eq!(bytes_read, 20 + 20);
        for (offset, expected) in [
            (0usize, uapi::binder_driver_return_protocol_BR_ACQUIRE),
            (20, uapi::binder_driver_return_protocol_BR_DECREFS),
        ] {
            let command: u32 = current_task
                .read_object(UserRef::new((read_buffer_addr + offset).unwrap()))
                .expect("read command");
            assert_eq!(command, expected, "command at offset {offset}");
        }
        assert!(owner.thread.lock().command_queue.is_empty());
        assert_eq!(owner.proc.lock().command_queue.len(), 1);
        assert!(owner.proc.lock().objects.get(&transient_obj_1.weak_ref_addr).is_none());
        assert!(owner.proc.lock().objects.get(&transient_obj_2.weak_ref_addr).is_none());

        // The next read returns the BR_RELEASE from the process queue (20 bytes).
        let bytes_read = device
            .handle_thread_read(
                &owner.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read 2");
        assert_eq!(bytes_read, 20);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_RELEASE);
        assert!(owner.proc.lock().command_queue.is_empty());

        guard.release(&mut RefCountActions::default_released());
    })
    .await;
}

#[fuchsia::test]
async fn multi_command_read_transient_acquire_ref_cancelled_with_small_buffer() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new_current(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);
        let transient_obj = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x7000),
            strong_ref_addr: UserAddress::from(0x8000),
        };

        // The thread queue has a transient AcquireRef (20 bytes if it were written), followed
        // by a TransactionComplete (4 bytes).
        queue_transient_acquire_ref(&owner, &client, transient_obj, false);
        owner.thread.lock().enqueue_command(Command::TransactionComplete.into());

        // A 4-byte read cancels the AcquireRef, which writes nothing, and returns the
        // BR_TRANSACTION_COMPLETE.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &owner.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: 4 },
            )
            .expect("handle_thread_read");
        assert_eq!(bytes_read, 4);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert!(owner.thread.lock().command_queue.is_empty());
        assert!(owner.proc.lock().objects.get(&transient_obj.weak_ref_addr).is_none());
    })
    .await;
}

#[fuchsia::test]
async fn multi_command_read_returns_written_commands_on_write_error() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new_current(current_task, &device);
        let obj_1 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1000),
            strong_ref_addr: UserAddress::from(0x2000),
        };
        let obj_2 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x3000),
            strong_ref_addr: UserAddress::from(0x4000),
        };

        let guard_1 = proc.register_live_object(obj_1);
        let guard_2 = proc.register_live_object(obj_2);

        // Enqueue 2 commands: AcquireRef (20 bytes) and IncRef (20 bytes).
        proc.thread.lock().enqueue_command(Command::AcquireRef(obj_1).into());
        proc.thread.lock().enqueue_command(Command::IncRef(obj_2).into());

        // The read buffer is large enough for both commands, but only its first 20 bytes are
        // mapped.
        let mapping_addr = map_memory(current_task, UserAddress::default(), 2 * *PAGE_SIZE);
        let second_page = (mapping_addr + *PAGE_SIZE).unwrap();
        current_task.mm().unwrap().unmap(second_page, *PAGE_SIZE as usize).unwrap();
        let read_buffer_addr = (mapping_addr + (*PAGE_SIZE - 20)).unwrap();

        // Writing the IncRef fails, so the read returns the AcquireRef that was already
        // written, rather than the error. The IncRef is put back in the queue.
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: 40 },
            )
            .expect("handle_thread_read 1");
        assert_eq!(bytes_read, 20);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_ACQUIRE);
        assert_eq!(proc.thread.lock().command_queue.len(), 1);

        // If writing the first command of a read fails, the read fails, and the command is put
        // back in the queue too.
        let err = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: second_page, length: 20 },
            )
            .expect_err("handle_thread_read 2 should fail");
        assert_eq!(err, errno!(EFAULT));
        assert_eq!(proc.thread.lock().command_queue.len(), 1);

        // The IncRef is returned by the next read into a writable buffer.
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: mapping_addr, length: 20 },
            )
            .expect("handle_thread_read 3");
        assert_eq!(bytes_read, 20);
        let command: u32 =
            current_task.read_object(UserRef::new(mapping_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_INCREFS);
        assert!(proc.thread.lock().command_queue.is_empty());

        guard_1.release(&mut RefCountActions::default_released());
        guard_2.release(&mut RefCountActions::default_released());
    })
    .await;
}

#[fuchsia::test]
async fn multi_command_read_puts_back_process_command_on_write_error() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new_current(current_task, &device);
        let obj_1 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1000),
            strong_ref_addr: UserAddress::from(0x2000),
        };
        let obj_2 = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x3000),
            strong_ref_addr: UserAddress::from(0x4000),
        };

        // The process queue has 2 commands: ReleaseRef (20 bytes) and DecRef (20 bytes).
        proc.proc.lock().command_queue.push_back(Command::ReleaseRef(obj_1).into());
        proc.proc.lock().command_queue.push_back(Command::DecRef(obj_2).into());

        // The read buffer is large enough for both commands, but only its first 20 bytes are
        // mapped.
        let mapping_addr = map_memory(current_task, UserAddress::default(), 2 * *PAGE_SIZE);
        let second_page = (mapping_addr + *PAGE_SIZE).unwrap();
        current_task.mm().unwrap().unmap(second_page, *PAGE_SIZE as usize).unwrap();
        let read_buffer_addr = (mapping_addr + (*PAGE_SIZE - 20)).unwrap();

        // Writing the DecRef fails, so the read returns the ReleaseRef that was already
        // written, and the DecRef is put back in the process queue.
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: 40 },
            )
            .expect("handle_thread_read 1");
        assert_eq!(bytes_read, 20);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_RELEASE);
        assert_matches!(
            proc.proc.lock().command_queue.front(),
            Some(QueuedCommand { command: Command::DecRef(o), .. }) if *o == obj_2
        );

        // The DecRef is returned by the next read into a writable buffer.
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: mapping_addr, length: 20 },
            )
            .expect("handle_thread_read 2");
        assert_eq!(bytes_read, 20);
        let command: u32 =
            current_task.read_object(UserRef::new(mapping_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_DECREFS);
        assert!(proc.proc.lock().command_queue.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn two_way_reply_is_put_back_on_write_error() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let task_b = create_task(current_task.kernel(), "task_b");
        let proc_a = BinderProcessFixture::new_current(current_task, &device);
        let proc_b = BinderProcessFixture::new_current(&task_b, &device);

        let trace_id = fuchsia_trace::Id::new();
        {
            // Thread A has the TwoWayTransactionComplete of the transaction it sends to
            // proc_b in its command queue.
            let mut thread_a = proc_a.thread.lock();
            thread_a
                .enqueue_command(QueuedCommand::new(Command::TwoWayTransactionComplete, trace_id));
            thread_a.transactions.push(TransactionRole::Sender(TransactionSender {
                target_proc: proc_b.proc.identifier(),
                target_thread: Some(proc_b.thread.tid.clone()),
                is_alive: true,
                target_thread_handle: Some(proc_b.thread.thread.clone()),
                trace_id,
            }));
        }

        // Proc B sends reply to Proc A's transaction.
        proc_b.thread.lock().transactions.push(TransactionRole::Receiver {
            peer: WeakBinderPeer::new(&proc_a.proc, &proc_a.thread),
            trace_id,
        });
        let reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 42,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_reply(&proc_b.context(&task_b), &mut Vec::new(), reply)
            .expect("handle_reply");

        // Thread A's command_queue now has [TwoWayTransactionComplete, Reply]. The read buffer
        // is large enough for both commands, but only its first 4 bytes are mapped.
        let mapping_addr = map_memory(current_task, UserAddress::default(), 2 * *PAGE_SIZE);
        let second_page = (mapping_addr + *PAGE_SIZE).unwrap();
        current_task.mm().unwrap().unmap(second_page, *PAGE_SIZE as usize).unwrap();
        let read_buffer_addr = (mapping_addr + (*PAGE_SIZE - 4)).unwrap();

        // Writing the reply fails, so the read returns the BR_TRANSACTION_COMPLETE that was
        // already written. The reply is put back in the queue, and the transaction is still
        // pending.
        let bytes_read = device
            .handle_thread_read(
                &proc_a.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: 4 + Command::MAX_SIZE },
            )
            .expect("proc_a handle_thread_read 1");
        assert_eq!(bytes_read, 4);
        let command: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_matches!(
            proc_a.thread.lock().command_queue.front(),
            Some(QueuedCommand { command: Command::Reply(..), .. })
        );
        assert_matches!(proc_a.thread.lock().transactions.last(), Some(TransactionRole::Sender(_)));

        // The next read into a writable buffer returns the BR_REPLY (68 bytes), which
        // completes the transaction.
        let bytes_read = device
            .handle_thread_read(
                &proc_a.context(current_task),
                &UserBuffer { address: mapping_addr, length: *PAGE_SIZE as usize },
            )
            .expect("proc_a handle_thread_read 2");
        assert_eq!(bytes_read, 68);
        let command: u32 =
            current_task.read_object(UserRef::new(mapping_addr)).expect("read command");
        assert_eq!(command, uapi::binder_driver_return_protocol_BR_REPLY);
        assert!(proc_a.thread.lock().transactions.is_empty());
        assert!(proc_a.thread.lock().command_queue.is_empty());
    })
    .await;
}

struct CloseTrackerFileOps {
    on_close: Box<dyn FnOnce() + Send + Sync>,
}

impl CloseTrackerFileOps {
    fn flag(closed: Arc<AtomicBool>) -> Self {
        Self {
            on_close: Box::new(move || {
                closed.store(true, Ordering::SeqCst);
            }),
        }
    }

    fn callback(on_close: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self { on_close: Box::new(on_close) }
    }
}

impl FileOps for CloseTrackerFileOps {
    fileops_impl_nonseekable!();
    fileops_impl_noop_sync!();

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        Ok(0)
    }

    fn close(self: Box<Self>, _file: &FileObjectState, _current_task: &CurrentTask) {
        (self.on_close)();
    }
}

#[fuchsia::test]
async fn write_read_drains_delayed_releaser_before_blocking_on_read() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        receiver.thread.lock().registration = RegistrationState::Main;
        receive_two_way_transaction(current_task, &device, &sender, &receiver);

        // Attach an owned FD to the active transaction so `BC_FREE_BUFFER` closes it during the
        // `BINDER_WRITE_READ` write phase and enqueues its `FileObject` on the delayed releaser.
        let closed = Arc::new(AtomicBool::new(false));
        let tracked_file = Anon::new_private_file(
            current_task,
            Box::new(CloseTrackerFileOps::flag(Arc::clone(&closed))),
            OpenFlags::RDWR,
            "[test:close_tracker]",
        );
        let owned_fd =
            current_task.files().add(current_task, tracked_file, FdFlags::empty()).expect("add fd");
        let buffer_addr = {
            let mut proc_state = receiver.proc.lock();
            let (&addr, active) =
                proc_state.active_transactions.iter_mut().next().expect("active transaction");
            active.state.owned_fds.push(owned_fd);
            addr
        };

        // Also pass an unused prefetched remote file handle so `ResolvedSourceFiles` drops its
        // `FileHandle` at the end of the write phase.
        let (remote_socket, peer_socket) = zx::Socket::create_stream();
        let prefetched_files = vec![fbinder::FileHandle {
            handle: Some(remote_socket.into()),
            flags: Some(fbinder::FileFlags::RIGHT_READABLE),
            fd: Some(99),
            ..Default::default()
        }];

        // Write `BC_FREE_BUFFER` + `BC_REPLY(TF_DEFER_COMPLETE)` and block reading the next
        // command in a single `BINDER_WRITE_READ` ioctl.
        let mut write_data = vec![];
        write_data.extend(uapi::binder_driver_command_protocol_BC_FREE_BUFFER.as_bytes());
        write_data.extend((buffer_addr.ptr() as binder_uintptr_t).as_bytes());
        write_data.extend(uapi::binder_driver_command_protocol_BC_REPLY.as_bytes());
        write_data.extend(struct_with_union_into_bytes!(binder_transaction_data {
            target.handle: 0,
            cookie: 0,
            code: 42,
            flags: transaction_flags_TF_DEFER_COMPLETE,
            sender_pid: 0,
            sender_euid: 0,
            data_size: 0,
            offsets_size: 0,
            data.ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1::default(),
        }));
        let write_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        current_task.write_memory(write_buffer_addr, &write_data).expect("write commands");
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let write_read_addr = map_object_anywhere(
            current_task,
            &binder_write_read {
                write_size: write_data.len() as u64,
                write_buffer: write_buffer_addr.ptr() as u64,
                read_size: *PAGE_SIZE,
                read_buffer: read_buffer_addr.ptr() as u64,
                ..binder_write_read::default()
            },
        );

        let oneway = QueuedCommand::from(largest_command(current_task, &sender));
        let thread = std::thread::spawn({
            let task = current_task.weak_task();
            let receiver_proc = WeakRef::<BinderProcess>::from(&receiver.proc);
            let closed = Arc::clone(&closed);

            move || {
                let task = task.upgrade().expect("task");
                while !task.read().is_blocked() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                // Observe whether both files dropped during the write phase were released while
                // `handle_thread_read` is still blocked, then always enqueue `oneway` before
                // asserting on the main thread so a test failure cannot leave the ioctl blocked.
                let was_closed = closed.load(Ordering::SeqCst);
                let peer_signals = peer_socket
                    .wait_one(zx::Signals::SOCKET_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                    .to_result();
                receiver_proc.upgrade().expect("receiver_proc").enqueue_command(oneway);
                (was_closed, peer_signals)
            }
        });

        device
            .ioctl(
                current_task,
                &receiver.proc,
                None,
                uapi::BINDER_WRITE_READ,
                write_read_addr.into(),
                prefetched_files,
            )
            .expect("BINDER_WRITE_READ ioctl");
        let (was_closed, peer_signals) = thread.join().expect("join");
        assert!(
            was_closed,
            "owned_fd closed by BC_FREE_BUFFER was not released before blocking on read"
        );
        let peer_signals =
            peer_signals.expect("prefetched file handle was not released before blocking on read");
        assert!(
            peer_signals.contains(zx::Signals::SOCKET_PEER_CLOSED),
            "expected SOCKET_PEER_CLOSED, got {peer_signals:?}"
        );

        let write_read = current_task
            .read_object(UserRef::<binder_write_read>::new(write_read_addr))
            .expect("read binder_write_read");
        assert_eq!(write_read.write_consumed, write_data.len() as u64);
        assert_eq!(
            write_read.read_consumed,
            (std::mem::size_of::<u32>() + Command::MAX_SIZE) as u64
        );
        let first_cmd: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read first cmd");
        let second_cmd: u32 = current_task
            .read_object(UserRef::new((read_buffer_addr + std::mem::size_of::<u32>()).unwrap()))
            .expect("read second cmd");
        assert_eq!(first_cmd, uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_eq!(second_cmd, uapi::binder_driver_return_protocol_BR_TRANSACTION_SEC_CTX);
    })
    .await;
}

#[fuchsia::test]
async fn write_read_flushes_staged_swap_call_before_draining_delayed_releaser() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let peer = BinderProcessFixture::new(current_task, &device);
        let server = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new_current(current_task, &device);

        // Give `client` an active transaction buffer with an owned FD so `BC_FREE_BUFFER` queues
        // its `FileObject` on the delayed releaser.
        receive_two_way_transaction(current_task, &device, &peer, &client);

        // Make `server` eligible for `StagedSwap::Call` by marking it deferred-reply-capable and
        // parking its thread in `available_threads`.
        server.proc.deferred_reply_capable.store(true, Ordering::Relaxed);
        server.thread.lock().registration = RegistrationState::Main;
        let _server_wait_guard = server.thread.lock().begin_wait();
        assert!(server.thread.lock().is_available());
        server.proc.available_threads.push(server.thread.weak_self.clone());

        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&server.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        let dispatched_before_close = Arc::new(AtomicBool::new(false));
        let tracked_file = Anon::new_private_file(
            current_task,
            Box::new(CloseTrackerFileOps::callback({
                let server_thread = WeakRef::<BinderThread>::from(&server.thread);
                let client_thread = WeakRef::<BinderThread>::from(&client.thread);
                let dispatched_before_close = Arc::clone(&dispatched_before_close);
                move || {
                    let server_thread = server_thread.upgrade().expect("server_thread");
                    assert_matches!(
                        server_thread.lock().command_queue.commands.front(),
                        Some(QueuedCommand { command: Command::Transaction { data, .. }, .. })
                            if data.code == 77
                    );
                    dispatched_before_close.store(true, Ordering::SeqCst);
                    client_thread
                        .upgrade()
                        .expect("client_thread")
                        .lock()
                        .enqueue_command(Command::DeadReply.into());
                }
            })),
            OpenFlags::RDWR,
            "[test:staged_swap_close_tracker]",
        );
        let owned_fd =
            current_task.files().add(current_task, tracked_file, FdFlags::empty()).expect("add fd");
        let buffer_addr = {
            let mut proc_state = client.proc.lock();
            let (&addr, active) =
                proc_state.active_transactions.iter_mut().next().expect("active transaction");
            active.state.owned_fds.push(owned_fd);
            addr
        };

        // Batch `BC_FREE_BUFFER` (which queues the file release) followed by a local two-way
        // `BC_TRANSACTION` (which stages `StagedSwap::Call`) in one `BINDER_WRITE_READ` ioctl.
        let mut write_data = vec![];
        write_data.extend(uapi::binder_driver_command_protocol_BC_FREE_BUFFER.as_bytes());
        write_data.extend((buffer_addr.ptr() as binder_uintptr_t).as_bytes());
        write_data.extend(uapi::binder_driver_command_protocol_BC_TRANSACTION.as_bytes());
        write_data.extend(struct_with_union_into_bytes!(binder_transaction_data {
            target.handle: handle.into(),
            cookie: 0,
            code: 77,
            flags: 0,
            sender_pid: 0,
            sender_euid: 0,
            data_size: 0,
            offsets_size: 0,
            data.ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1::default(),
        }));
        let write_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        current_task.write_memory(write_buffer_addr, &write_data).expect("write commands");
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let write_read_addr = map_object_anywhere(
            current_task,
            &binder_write_read {
                write_size: write_data.len() as u64,
                write_buffer: write_buffer_addr.ptr() as u64,
                read_size: *PAGE_SIZE,
                read_buffer: read_buffer_addr.ptr() as u64,
                ..binder_write_read::default()
            },
        );

        device
            .ioctl(
                current_task,
                &client.proc,
                None,
                uapi::BINDER_WRITE_READ,
                write_read_addr.into(),
                Vec::new(),
            )
            .expect("BINDER_WRITE_READ ioctl");

        assert!(dispatched_before_close.load(Ordering::SeqCst));
        assert!(server.proc.available_threads.is_empty());
        let write_read = current_task
            .read_object(UserRef::<binder_write_read>::new(write_read_addr))
            .expect("read binder_write_read");
        assert_eq!(write_read.write_consumed, write_data.len() as u64);
        assert_eq!(write_read.read_consumed, (2 * std::mem::size_of::<u32>()) as u64);
        let first_cmd: u32 =
            current_task.read_object(UserRef::new(read_buffer_addr)).expect("read first cmd");
        let second_cmd: u32 = current_task
            .read_object(UserRef::new((read_buffer_addr + std::mem::size_of::<u32>()).unwrap()))
            .expect("read second cmd");
        assert_eq!(first_cmd, uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_eq!(second_cmd, uapi::binder_driver_return_protocol_BR_DEAD_REPLY);
    })
    .await;
}
