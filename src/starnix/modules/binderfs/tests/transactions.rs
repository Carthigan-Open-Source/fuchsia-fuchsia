// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{
    BASE_ADDR, BinderProcessFixture, VMO_LENGTH, register_binder_object, send_two_way_transaction,
    set_task_selinux_context,
};
use crate::binder::{BinderDevice, IntoResolvedSourceFiles, OperationContext, StagedSwap};
use crate::fs::BinderFs;
use crate::objects::{
    BinderObject, BinderObjectFlags, FlatBinderObject, Handle, LocalBinderObject, RefCountActions,
    TransactionData,
};
use crate::process::BinderProcess;
use crate::resource_accessor::ResourceAccessor;
use crate::shared_memory::{SharedMemory, TransactionBuffers};
use crate::thread::{
    BinderThread, BinderThreadState, Command, QueuedCommand, RegistrationState, StagedSwapCall,
    TransactionError, TransactionRole, TransactionSender, WeakBinderPeer,
};
use crate::user_memory_cursor::UserMemoryCursor;
use assert_matches::assert_matches;
use starnix_core::mm::memory::MemoryObject;
use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt, PAGE_SIZE};
use starnix_core::security;
use starnix_core::task::{CurrentTask, ExitStatus};
use starnix_core::testing::*;
use starnix_core::vfs::{
    FdFlags, FdNumber, FileHandle, FileSystemOptions, VecOutputBuffer, WhatToMount,
};
use starnix_types::ownership::{Releasable, release_after};
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::{EFAULT, EINVAL, ENOMEM, EPERM, EPROTO};
use starnix_uapi::file_mode::mode;
use starnix_uapi::mount_flags::MountpointFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::union::struct_with_union_into_bytes;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::{
    BINDER_TYPE_BINDER, BINDER_TYPE_FD, BINDER_TYPE_FDA, BINDER_TYPE_HANDLE, BINDER_TYPE_PTR,
    binder_buffer_object, binder_driver_return_protocol_BR_DEAD_REPLY,
    binder_driver_return_protocol_BR_FAILED_REPLY, binder_driver_return_protocol_BR_OK,
    binder_extended_error, binder_fd_array_object, binder_fd_object, binder_object_header,
    binder_transaction_data, binder_transaction_data__bindgen_ty_1,
    binder_transaction_data__bindgen_ty_2, binder_transaction_data__bindgen_ty_2__bindgen_ty_1,
    binder_transaction_data_sg, binder_uintptr_t, binder_write_read, errno, flat_binder_object,
    transaction_flags_TF_DEFER_COMPLETE, transaction_flags_TF_ONE_WAY, uapi,
};
use std::ffi::CStr;
use std::sync::Arc;
use zerocopy::IntoBytes;

#[fuchsia::test]
async fn transaction_error_dispatch() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new(current_task, &device);

        TransactionError::Malformed(errno!(EINVAL)).dispatch(&proc.thread).expect("no error");
        assert_matches!(
            proc.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::FailedReply, .. })
        );
        let ee = proc.thread.lock().take_extended_error().expect("extended error");
        assert_eq!(ee.command, binder_driver_return_protocol_BR_FAILED_REPLY);
        assert_eq!(ee.param, EINVAL.return_value() as i32);

        TransactionError::Failure(errno!(EINVAL)).dispatch(&proc.thread).expect("no error");
        assert_matches!(
            proc.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::FailedReply, .. })
        );

        TransactionError::Dead(None).dispatch(&proc.thread).expect("no error");
        assert_matches!(
            proc.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::DeadReply, .. })
        );

        // `From<Errno>` preserves non-SELinux `EACCES` and `EPERM` distinctly.
        assert_eq!(
            TransactionError::from(errno!(EACCES)),
            TransactionError::Failure(errno!(EACCES))
        );
        assert_eq!(TransactionError::from(errno!(EPERM)), TransactionError::Failure(errno!(EPERM)));
    })
    .await;
}

#[fuchsia::test]
async fn next_oneway_transaction_scheduled_after_buffer_freed() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Insert a binder object for the receiver, and grab a handle to it in the sender.
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (object, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Construct a oneway transaction to send from the sender to the receiver.
        const FIRST_TRANSACTION_CODE: u32 = 42;
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: FIRST_TRANSACTION_CODE,
                flags: transaction_flags_TF_ONE_WAY,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        // Submit the transaction.
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
            .expect("failed to handle the transaction");

        // The thread is ineligible to take the command (not sleeping) so check the process queue.
        assert_matches!(
            receiver.proc.lock().command_queue.front(),
            Some(QueuedCommand {
                command: Command::OnewayTransaction(TransactionData {
                    code: FIRST_TRANSACTION_CODE,
                    peer_pid: None,
                    ..
                }),
                ..
            })
        );

        // The object should not have the transaction queued on it, as it was immediately scheduled.
        // But it should be marked as handling a oneway.
        assert!(
            object.lock().handling_oneway_transaction,
            "object oneway queue should be marked as being handled"
        );

        // Queue another transaction.
        const SECOND_TRANSACTION_CODE: u32 = 43;
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: SECOND_TRANSACTION_CODE,
                flags: transaction_flags_TF_ONE_WAY,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
            .expect("transaction queued");

        // There should now be an entry in the queue.
        assert_eq!(object.lock().oneway_transactions.len(), 1);

        // The process queue should be unchanged. Simulate dispatching the command.
        let buffer_addr = match receiver
            .proc
            .lock()
            .command_queue
            .pop_front()
            .expect("the first oneway transaction should be queued on the process")
        {
            QueuedCommand {
                command:
                    Command::OnewayTransaction(TransactionData {
                        code: FIRST_TRANSACTION_CODE,
                        buffers: TransactionBuffers { data, .. },
                        ..
                    }),
                ..
            } => data.address,
            _ => panic!("unexpected command in process queue"),
        };

        // Now the receiver issues the `BC_FREE_BUFFER` command, which should queue up the next
        // oneway transaction, guaranteeing sequential execution.
        receiver.proc.handle_free_buffer(buffer_addr).expect("failed to free buffer");

        assert!(object.lock().oneway_transactions.is_empty(), "oneway queue should now be empty");
        assert!(
            object.lock().handling_oneway_transaction,
            "object oneway queue should still be marked as being handled"
        );

        // The process queue should have a new transaction. Simulate dispatching the command.
        let buffer_addr = match receiver
            .proc
            .lock()
            .command_queue
            .pop_front()
            .expect("the second oneway transaction should be queued on the process")
        {
            QueuedCommand {
                command:
                    Command::OnewayTransaction(TransactionData {
                        code: SECOND_TRANSACTION_CODE,
                        buffers: TransactionBuffers { data, .. },
                        ..
                    }),
                ..
            } => data.address,
            _ => panic!("unexpected command in process queue"),
        };

        // Now the receiver issues the `BC_FREE_BUFFER` command, which should end oneway handling.
        receiver.proc.handle_free_buffer(buffer_addr).expect("failed to free buffer");

        assert!(object.lock().oneway_transactions.is_empty(), "oneway queue should still be empty");
        assert!(
            !object.lock().handling_oneway_transaction,
            "object oneway queue should no longer be marked as being handled"
        );
    })
    .await;
}

#[fuchsia::test]
async fn synchronous_transactions_bypass_oneway_transaction_queue() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Insert a binder object for the receiver, and grab a handle to it in the sender.
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (object, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Construct a oneway transaction to send from the sender to the receiver.
        const ONEWAY_TRANSACTION_CODE: u32 = 42;
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: ONEWAY_TRANSACTION_CODE,
                flags: transaction_flags_TF_ONE_WAY,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        // Submit the transaction twice so that the queue is populated.
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
            .expect("failed to handle the transaction");
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
            .expect("failed to handle the transaction");

        // The thread is ineligible to take the command (not sleeping) so check (and dequeue)
        // the process queue.
        assert_matches!(
            receiver.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::OnewayTransaction(TransactionData {
                    code: ONEWAY_TRANSACTION_CODE,
                    ..
                }),
                ..
            })
        );

        // The object should also have the second transaction queued on it.
        assert!(
            object.lock().handling_oneway_transaction,
            "object oneway queue should be marked as being handled"
        );
        assert_eq!(
            object.lock().oneway_transactions.len(),
            1,
            "object oneway queue should have second transaction queued"
        );

        // Queue a synchronous (request/response) transaction.
        const SYNC_TRANSACTION_CODE: u32 = 43;
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: SYNC_TRANSACTION_CODE,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
            .expect("sync transaction queued");

        assert_eq!(
            object.lock().oneway_transactions.len(),
            1,
            "oneway queue should not have grown"
        );

        // The process queue should now have the synchronous transaction queued.
        assert_matches!(
            receiver.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand {
                command: Command::Transaction {
                    data: TransactionData { code: SYNC_TRANSACTION_CODE, .. },
                    ..
                },
                ..
            })
        );
    })
    .await;
}

#[fuchsia::test]
async fn dead_reply_when_transaction_recipient_proc_dies() {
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
            receiver.proc.lock().command_queue.front(),
            Some(QueuedCommand { command: Command::Transaction { .. }, .. })
        );

        // Drop the receiving process.
        std::mem::drop(receiver);

        // Check that there is a dead reply command for the sending thread.
        assert_matches!(
            sender.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::DeadReply, .. })
        );
        // Check that the transaction has been popped.
        assert_matches!(sender.thread.lock().transactions.pop(), None);
    })
    .await;
}

#[fuchsia::test]
async fn dead_reply_when_transaction_recipient_proc_dies_not_top_transaction() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let second_receiver = BinderProcessFixture::new(current_task, &device);

        // Create the first transaction, which will be sent from `sender` to `receiver`.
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

        // Create the second transaction, which will be sent from `sender` to
        // `second_receiver`.
        const OBJECT_ADDR_2: UserAddress = UserAddress::const_from(0x20);
        let (_, guard) = register_binder_object(
            &second_receiver.proc,
            OBJECT_ADDR_2,
            (OBJECT_ADDR_2 + 1u64).unwrap(),
        );
        let second_handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());
        const SECOND_TRANSACTION_CODE: u32 = 43;
        let second_transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: SECOND_TRANSACTION_CODE,
                target: binder_transaction_data__bindgen_ty_1 { handle: second_handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        // Submit the transactions, creating a transaction stack where the transaction
        // targeting `second_receiver` is on top.
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
            .expect("failed to handle the transaction");
        assert_matches!(
            sender.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::TwoWayTransactionComplete, .. })
        );
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), second_transaction)
            .expect("failed to handle the transaction");
        assert_matches!(
            sender.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::TwoWayTransactionComplete, .. })
        );

        // Check that both receivers have a transaction scheduled.
        assert_matches!(
            receiver.proc.lock().command_queue.front(),
            Some(QueuedCommand { command: Command::Transaction { .. }, .. })
        );
        assert_matches!(
            second_receiver.proc.lock().command_queue.front(),
            Some(QueuedCommand { command: Command::Transaction { .. }, .. })
        );

        // Drop the receiving process for the bottom transaction.
        std::mem::drop(receiver);

        // Check that there are no dead replies waiting for the thread, and that no
        // transactions have been popped, since `receiver` was not the target of the top
        // transaction.
        assert_matches!(sender.thread.lock().command_queue.commands.front(), None);
        assert_eq!(sender.thread.lock().transactions.len(), 2);

        // Drop the second receiver.
        std::mem::drop(second_receiver);

        // Check that there is one dead reply now, and that one transaction has been popped.
        assert_matches!(
            sender.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::DeadReply, .. })
        );
        assert_eq!(sender.thread.lock().transactions.len(), 1);

        // Read out the first dead reply and verify that there is still one pending transaction
        // left (the bottom one, targeting `receiver`).
        let read_buffer_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
        device
            .handle_thread_read(
                &sender.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("read command");
        assert_eq!(sender.thread.lock().transactions.len(), 1);

        // Make sure that there is no command left to be processed, but that the next time the
        // thread handles a read, it detects that the top transaction is dead, generates a dead
        // reply, and pops the transaction.
        assert_matches!(sender.thread.lock().command_queue.commands.front(), None);
        device
            .handle_thread_read(
                &sender.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("read command");
        // Verify that the transaction was popped by the dead reply.
        assert_eq!(sender.thread.lock().transactions.len(), 0);
    })
    .await;
}

#[fuchsia::test]
async fn dead_reply_when_transaction_recipient_thread_dies() {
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
            receiver.proc.lock().command_queue.front(),
            Some(QueuedCommand { command: Command::Transaction { .. }, .. })
        );

        // Drop the receiving process.
        std::mem::drop(receiver);

        // Check that there is a dead reply command for the sending thread.
        assert_matches!(
            sender.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::DeadReply, .. })
        );
        assert_matches!(sender.thread.lock().transactions.pop(), None);
    })
    .await;
}

#[fuchsia::test]
async fn dead_reply_when_transaction_recipient_thread_dies_while_processing_reply() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);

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
        // Pretend the client thread is waiting for commands, so that it can be scheduled commands.
        let fake_waiter = {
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

        // Check that the receiving process has a transaction scheduled. Because the thread is
        // available, the command ends up directly on the thread's command queue.
        assert_matches!(
            receiver.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::Transaction { .. }, .. })
        );

        // Have the thread dequeue the command.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("read command");
        drop(fake_waiter);

        // The thread should now have an empty command list and an ongoing transaction.
        assert!(receiver.thread.lock().command_queue.is_empty());
        assert!(!receiver.thread.lock().transactions.is_empty());

        // Drop the receiving process and thread.
        std::mem::drop(receiver);

        // Check that there is a dead reply command for the sending thread.
        assert_matches!(
            sender.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::DeadReply, .. })
        );
        assert_matches!(sender.thread.lock().transactions.pop(), None);
    })
    .await;
}

#[fuchsia::test]
async fn failed_reply_when_transaction_reply_is_too_big() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);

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
        // Pretend the client thread is waiting for commands, so that it can be scheduled commands.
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

        // Check that the receiving process' thread has a transaction scheduled.
        assert_matches!(
            receiver.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::Transaction { .. }, .. })
        );

        // Have the thread dequeue the command.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("read command");

        // The thread should now have an empty command list and an ongoing transaction.
        assert!(receiver.thread.lock().command_queue.is_empty());
        assert!(!receiver.thread.lock().transactions.is_empty());

        // Respond to the transaction with too much data.
        let reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: FIRST_TRANSACTION_CODE,
                ..binder_transaction_data::default()
            },
            buffers_size: (u64::MAX / 2) & !7,
        };

        // Submit the reply. It cannot be delivered, but the receiving thread is done with the
        // transaction, so it gets a BR_TRANSACTION_COMPLETE rather than an error.
        device
            .handle_reply(&receiver.context(current_task), &mut Vec::new(), reply)
            .expect("handle_reply");
        assert!(receiver.thread.lock().transactions.is_empty());
        assert_matches!(
            receiver.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::TransactionComplete, .. })
        );
        assert!(receiver.thread.lock().command_queue.is_empty());

        // The failure is reported to the sending thread instead, which ends its transaction.
        assert_matches!(
            sender.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::FailedReply, .. })
        );
        assert!(sender.thread.lock().command_queue.is_empty());
        assert!(sender.thread.lock().transactions.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn malformed_reply_reports_failed_reply_to_caller() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        send_two_way_transaction(current_task, &device, &sender, &receiver);

        assert_matches!(
            sender.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::TwoWayTransactionComplete, .. })
        );
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("receiver handle_thread_read");

        // Reply with a null payload buffer pointer so copying triggers EFAULT.
        let mut reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 42,
                data_size: 16,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        reply.transaction_data.data.ptr.buffer = 0;

        device
            .handle_reply(&receiver.context(current_task), &mut Vec::new(), reply)
            .expect("handle_reply");
        assert_matches!(
            receiver.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::TransactionComplete, .. })
        );
        assert!(receiver.thread.lock().command_queue.is_empty());

        assert_matches!(
            sender.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::FailedReply, .. })
        );
        let ee = sender.thread.lock().take_extended_error().expect("extended error");
        assert_eq!(ee.command, binder_driver_return_protocol_BR_FAILED_REPLY);
        assert_eq!(ee.param, -(EFAULT.error_code() as i32));
        assert!(sender.thread.lock().command_queue.is_empty());
        assert!(sender.thread.lock().transactions.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn reply_without_transaction_to_reply_to_keeps_pending_transaction() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        send_two_way_transaction(current_task, &device, &sender, &receiver);

        // The sending thread is waiting for the reply to its own transaction, so it has
        // nothing to reply to.
        let reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 42,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        assert_eq!(
            device.handle_reply(&sender.context(current_task), &mut Vec::new(), reply),
            Err(TransactionError::Malformed(errno!(EPROTO)))
        );

        // Its transaction is still pending, and completes when the receiving thread replies.
        assert_matches!(sender.thread.lock().transactions.last(), Some(TransactionRole::Sender(_)));
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("receiver handle_thread_read");
        device
            .handle_reply(&receiver.context(current_task), &mut Vec::new(), reply)
            .expect("handle_reply");

        let bytes_read = device
            .handle_thread_read(
                &sender.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("sender handle_thread_read");
        let command_size = std::mem::size_of::<u32>();
        assert_eq!(bytes_read, 2 * command_size + std::mem::size_of::<binder_transaction_data>());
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
async fn test_process_queue_unhandled_command_stuck_during_synchronous_call() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc_a = BinderProcessFixture::new_current(current_task, &device);
        let proc_b = BinderProcessFixture::new_current(current_task, &device);

        // Register binder object on proc_b so proc_a can call proc_b synchronously.
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&proc_b.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle_b = proc_a
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Create a second thread (looper_thread) in proc_a representing a binder looper thread.
        let looper_task = current_task.clone_task_for_test(
            (starnix_uapi::CLONE_VM | starnix_uapi::CLONE_THREAD | starnix_uapi::CLONE_SIGHAND)
                as u64,
            None,
        );
        let looper_thread = proc_a
            .proc
            .find_or_register_thread(&looper_task.task)
            .expect("register looper thread");

        // Make looper_thread registered as Auxiliary looper and waiting for commands.
        let looper_waiter = {
            let mut looper_state = looper_thread.lock();
            looper_state.registration = RegistrationState::Auxiliary;
            looper_state.begin_wait()
        };

        // 1. proc_a.thread (main thread) sends synchronous transaction to proc_b.
        let transaction_to_b = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 100,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle_b.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(
                &proc_a.context(current_task),
                &mut Vec::new(),
                transaction_to_b,
            )
            .expect("handle_transaction to proc_b");

        // 2. A process-directed command is enqueued on proc_a.
        let oneway_to_a = Command::OnewayTransaction(TransactionData {
            peer_pid: Some(proc_b.proc.key.clone()),
            peer_tid: proc_b.thread.tid.clone(),
            peer_euid: current_task.current_creds().euid,
            object: FlatBinderObject::Remote { handle: Handle::ContextManager },
            code: 200,
            flags: transaction_flags_TF_ONE_WAY,
            buffers: TransactionBuffers::default(),
        });
        proc_a.proc.enqueue_command(oneway_to_a.into());

        // 3. proc_b sends reply back to proc_a.thread.
        let reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 100,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        {
            let mut proc_b_thread_state = proc_b.thread.lock();
            proc_b_thread_state.transactions.push(TransactionRole::Receiver {
                peer: WeakBinderPeer::new(&proc_a.proc, &proc_a.thread),
                trace_id: fuchsia_trace::Id::new(),
            });
        }
        device
            .handle_reply(&proc_b.context(current_task), &mut Vec::new(), reply)
            .expect("handle_reply to proc_a");

        // 4. proc_a.thread reads from driver once and receives BR_TRANSACTION_COMPLETE followed
        // by BR_REPLY.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &proc_a.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("proc_a.thread handle_thread_read");
        let command_size = std::mem::size_of::<u32>();
        assert_eq!(
            bytes_read,
            2 * command_size + std::mem::size_of::<binder_transaction_data>()
        );
        let commands = current_task
            .read_objects_to_array::<u32, 2>(UserRef::new(read_buffer_addr))
            .expect("read commands");
        assert_eq!(commands[0], uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_eq!(commands[1], uapi::binder_driver_return_protocol_BR_REPLY);

        // proc_a.thread returns to userspace. It will NOT call handle_thread_read again!
        assert!(proc_a.thread.lock().transactions.is_empty());

        // 5. Verify that looper_thread (which was waiting in available_threads) handles
        // the process queue command without requiring proc_a.thread to re-enter handle_thread_read.
        let looper_context = OperationContext::new(
            &looper_task,
            &proc_a.proc,
            &looper_thread,
            looper_task.as_memory_accessor().expect("as_memory_accessor"),
        );
        device
            .handle_thread_read(
                &looper_context,
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("looper_thread handle_thread_read");

        // Process command queue should now be empty and processed by looper_thread!
        assert!(
            proc_a.proc.lock().command_queue.is_empty(),
            "The process queue command should be successfully handled and drained by the looper thread!"
        );

        drop(looper_waiter);
        looper_thread.release(current_task.kernel());
    })
    .await;
}

fn create_fd_reply(
    current_task: &CurrentTask,
    code: u32,
    cookie: binder_uintptr_t,
) -> (FileHandle, binder_transaction_data_sg) {
    let file = PanickingFile::new_file(current_task);
    let server_fd = current_task.add_file(file.clone(), FdFlags::CLOEXEC).expect("add server file");
    let reply_data_bytes = struct_with_union_into_bytes!(binder_fd_object {
        hdr.type_: BINDER_TYPE_FD,
        pad_flags: 0,
        cookie: cookie,
        __bindgen_anon_1.fd: server_fd.raw() as u32,
    });
    let reply_data_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
    let reply_offsets_addr = (reply_data_addr
        + current_task
            .write_memory(reply_data_addr, &reply_data_bytes)
            .expect("write reply fd object"))
    .unwrap();
    let offset_zero: binder_uintptr_t = 0;
    current_task
        .write_object(UserRef::new(reply_offsets_addr), &offset_zero)
        .expect("write reply offsets");

    let reply = binder_transaction_data_sg {
        transaction_data: binder_transaction_data {
            code,
            data_size: reply_data_bytes.len() as u64,
            offsets_size: std::mem::size_of::<binder_uintptr_t>() as u64,
            data: binder_transaction_data__bindgen_ty_2 {
                ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                    buffer: reply_data_addr.ptr() as u64,
                    offsets: reply_offsets_addr.ptr() as u64,
                },
            },
            ..binder_transaction_data::default()
        },
        buffers_size: 0,
    };
    (file, reply)
}

fn assert_received_fd_reply(
    target_thread: &BinderThread,
    target_task: &CurrentTask,
    expected_cookie: binder_uintptr_t,
    expected_file: &FileHandle,
) {
    assert_matches!(
        target_thread.lock().command_queue.pop_front(),
        Some(QueuedCommand { command: Command::TwoWayTransactionComplete, .. })
    );
    let reply_buffer = match target_thread.lock().command_queue.pop_front() {
        Some(QueuedCommand {
            command: Command::Reply(TransactionData { buffers, .. }), ..
        }) => buffers.data,
        other => panic!("expected Command::Reply on target thread, got {:?}", other),
    };

    let translated_fd_obj: binder_fd_object = target_task
        .task
        .read_object(UserRef::new(reply_buffer.address))
        .expect("read translated binder_fd_object from target thread memory");
    assert_eq!(translated_fd_obj.hdr.type_, BINDER_TYPE_FD);
    assert_eq!(translated_fd_obj.cookie, expected_cookie);
    // SAFETY: `binder_fd_object` was written by the binder driver with the `fd` union
    // variant initialized.
    let client_fd = FdNumber::from_raw(unsafe { translated_fd_obj.__bindgen_anon_1.fd } as i32);
    let received_file = target_task
        .files()
        .get_allowing_opath(client_fd)
        .expect("transferred fd should exist in target thread file table");
    assert!(Arc::ptr_eq(&received_file, expected_file));
}

#[fuchsia::test]
async fn test_reply_with_fd_during_thread_churn() {
    spawn_kernel_and_run(async |current_task| {
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        const TRANSACTION_CODE: u32 = 100;
        const FD_COOKIE: binder_uintptr_t = 0x55AA;
        const CHURN_THREAD_COUNT: usize = 8;

        let device = BinderDevice::default();
        let client = BinderProcessFixture::new(current_task, &device);
        let server = BinderProcessFixture::new_current(current_task, &device);

        let (_, guard) =
            register_binder_object(&server.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle_server = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        let clone_flags = (starnix_uapi::CLONE_VM
            | starnix_uapi::CLONE_THREAD
            | starnix_uapi::CLONE_SIGHAND
            | starnix_uapi::CLONE_FILES) as u64;

        // Spawn churning threads in the client process before and after the worker thread so
        // unordered iteration over ThreadGroup::tasks encounters mid-exit threads.
        let mut churn_tasks = Vec::with_capacity(CHURN_THREAD_COUNT);
        for _ in 0..(CHURN_THREAD_COUNT / 2) {
            churn_tasks.push(client.task().clone_task_for_test(clone_flags, None));
        }

        let worker_task = client.task().clone_task_for_test(clone_flags, None);
        let worker_thread =
            client.proc.find_or_register_thread(&worker_task.task).expect("register worker thread");

        for _ in 0..(CHURN_THREAD_COUNT / 2) {
            churn_tasks.push(client.task().clone_task_for_test(clone_flags, None));
        }

        // Have the client worker thread initiate a synchronous transaction to the server.
        let worker_context = OperationContext::new(
            &worker_task,
            &client.proc,
            &worker_thread,
            worker_task.as_memory_accessor().expect("as_memory_accessor"),
        );
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: TRANSACTION_CODE,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle_server.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(&worker_context, &mut Vec::new(), transaction)
            .expect("handle_transaction from worker");

        // Dequeue the transaction on the server so server.thread records the caller on its
        // transaction stack.
        let server_read_buffer = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        device
            .handle_thread_read(
                &server.context(current_task),
                &UserBuffer { address: server_read_buffer, length: *PAGE_SIZE as usize },
            )
            .expect("server reads transaction");

        // While the leader is running with an intact file table, get_task() prioritizes it.
        assert!(Arc::ptr_eq(&client.proc.get_task().expect("get_task"), &client.task().task));

        // Simulate concurrent thread teardown in the client process: clear the file descriptor
        // table on the leader thread and all churning threads while they are still marked
        // running (the window in CurrentTask::exit between clearing running_state.files and
        // clearing task.running_state).
        *client.task().running_state().files.lock() = None;
        assert!(client.task().task.is_running());
        assert!(client.task().task.files().is_err());
        assert!(client.thread.get_task().is_none());
        for churn_task in &churn_tasks {
            *churn_task.running_state().files.lock() = None;
            assert!(churn_task.task.is_running());
            assert!(churn_task.task.files().is_err());
        }

        // Both direct thread task lookup and process-level running task selection must resolve
        // to the live worker task with an intact file table.
        assert!(Arc::ptr_eq(&worker_thread.get_task().expect("get_task"), &worker_task.task));
        assert!(Arc::ptr_eq(&client.proc.get_task().expect("get_task"), &worker_task.task));

        // Prepare a synchronous reply from the server containing a BINDER_TYPE_FD object.
        let (file, reply) = create_fd_reply(current_task, TRANSACTION_CODE, FD_COOKIE);

        device
            .handle_reply(&server.context(current_task), &mut Vec::new(), reply)
            .expect("handle_reply with fd should succeed during thread churn");

        // Verify the worker thread received TwoWayTransactionComplete followed by Reply (not
        // DeadReply), and that the transferred FD was installed in the worker's file table.
        assert_received_fd_reply(&worker_thread, &worker_task, FD_COOKIE, &file);

        // Verify that if `worker_task` clears its file table while a sibling thread retains
        // a live `FdTable`, `handle_reply` does not fall back to another thread's file table
        // and instead delivers `DeadReply`.
        assert_matches!(
            server.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::TransactionComplete, .. })
        );
        device
            .handle_transaction(&worker_context, &mut Vec::new(), transaction)
            .expect("second handle_transaction from worker");
        device
            .handle_thread_read(
                &server.context(current_task),
                &UserBuffer { address: server_read_buffer, length: *PAGE_SIZE as usize },
            )
            .expect("server reads second transaction");

        let unshared_files = worker_task.running_state().fork_files();
        *churn_tasks[0].running_state().files.lock() = unshared_files;
        *worker_task.running_state().files.lock() = None;
        assert!(worker_thread.get_task().is_none());
        assert!(Arc::ptr_eq(&client.proc.get_task().expect("get_task"), &churn_tasks[0].task));

        device
            .handle_reply(&server.context(current_task), &mut Vec::new(), reply)
            .expect("handle_reply should complete when caller thread files are gone");
        assert_matches!(
            worker_thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::TwoWayTransactionComplete, .. })
        );
        assert_matches!(
            worker_thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::DeadReply, .. })
        );

        // If the remaining live thread also clears its file table, no live task with an
        // intact file table remains in the process.
        *churn_tasks[0].running_state().files.lock() = None;
        assert!(worker_thread.get_task().is_none());
        assert!(client.proc.get_task().is_none());

        // Clean up auxiliary tasks and threads.
        worker_thread.release(current_task.kernel());
        for churn_task in &churn_tasks {
            churn_task.write().set_exiting(ExitStatus::Exit(0));
        }
        worker_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn test_reply_to_auxiliary_thread_when_leader_exits() {
    spawn_kernel_and_run(async |current_task| {
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        const TRANSACTION_CODE: u32 = 200;
        const FD_COOKIE: binder_uintptr_t = 0x77CC;

        let device = BinderDevice::default();
        let mut client = BinderProcessFixture::new(current_task, &device);
        let server = BinderProcessFixture::new_current(current_task, &device);

        let (_, guard) =
            register_binder_object(&server.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle_server = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Spawn an auxiliary binder thread in the client process.
        let clone_flags = (starnix_uapi::CLONE_VM
            | starnix_uapi::CLONE_THREAD
            | starnix_uapi::CLONE_SIGHAND
            | starnix_uapi::CLONE_FILES) as u64;
        let aux_task = client.task().clone_task_for_test(clone_flags, None);
        let aux_thread =
            client.proc.find_or_register_thread(&aux_task.task).expect("register auxiliary thread");
        aux_thread.lock().registration = RegistrationState::Auxiliary;

        // Send a synchronous transaction from the auxiliary thread to the server.
        let aux_context = OperationContext::new(
            &aux_task,
            &client.proc,
            &aux_thread,
            aux_task.as_memory_accessor().expect("as_memory_accessor"),
        );
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: TRANSACTION_CODE,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle_server.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(&aux_context, &mut Vec::new(), transaction)
            .expect("handle_transaction from auxiliary thread");

        // Dequeue the transaction on the server.
        let server_read_buffer = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        device
            .handle_thread_read(
                &server.context(current_task),
                &UserBuffer { address: server_read_buffer, length: *PAGE_SIZE as usize },
            )
            .expect("server reads transaction");

        // Before the leader exits, get_task() prioritizes the leader.
        assert!(Arc::ptr_eq(&client.proc.get_task().expect("get_task"), &client.task().task));

        // Exit the client thread group leader while the auxiliary thread remains alive and
        // waiting for the reply.
        client.proc.unregister_thread(client.task().kernel(), &client.thread.tid);
        let leader_task = client.task.take().expect("client leader task");
        leader_task.write().set_exiting(ExitStatus::Exit(0));
        drop(leader_task);

        assert!(client.proc.key.get_task().is_err());
        assert!(client.thread.get_task().is_none());
        assert!(aux_task.task.is_running());
        assert!(Arc::ptr_eq(&aux_thread.get_task().expect("get_task"), &aux_task.task));
        assert!(Arc::ptr_eq(&client.proc.get_task().expect("get_task"), &aux_task.task));

        // Send a synchronous reply containing an FD from the server to the auxiliary thread.
        let (file, reply) = create_fd_reply(current_task, TRANSACTION_CODE, FD_COOKIE);

        device
            .handle_reply(&server.context(current_task), &mut Vec::new(), reply)
            .expect("handle_reply to auxiliary thread after leader exits");

        assert_received_fd_reply(&aux_thread, &aux_task, FD_COOKIE, &file);

        aux_thread.release(current_task.kernel());
        aux_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

/// Dispatches a one-way `TXN_SECURITY_CTX` transaction into a receiver whose shared memory VMO
/// is pre-filled with `0xff` bytes, returning the backing VMO and allocated `security_context`
/// buffer descriptor.
fn execute_security_context_transaction(
    current_task: &mut CurrentTask,
) -> (MemoryObject, UserBuffer) {
    let device = BinderDevice::default();
    let sender = BinderProcessFixture::new_current(current_task, &device);
    let receiver = BinderProcessFixture::new(current_task, &device);

    let memory =
        MemoryObject::from(zx::Vmo::create(VMO_LENGTH as u64).expect("failed to create VMO"));
    // Pre-fill the VMO with non-zero bytes so tests can distinguish written NUL terminators
    // from untouched alignment padding.
    memory.write(&vec![0xffu8; VMO_LENGTH], 0).expect("failed to fill VMO");
    *receiver.proc.shared_memory.lock() = Some(
        SharedMemory::map(&memory, BASE_ADDR, VMO_LENGTH).expect("failed to map shared memory"),
    );

    const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
    let (object, guard) = BinderObject::new(
        &receiver.proc,
        LocalBinderObject {
            weak_ref_addr: OBJECT_ADDR,
            strong_ref_addr: (OBJECT_ADDR + 1u64).unwrap(),
        },
        BinderObjectFlags::TXN_SECURITY_CTX,
    );
    receiver.proc.lock().objects.insert(OBJECT_ADDR, object);
    let handle = sender
        .proc
        .lock()
        .handles
        .insert_for_transaction(guard, &mut RefCountActions::default_released());

    let transaction = binder_transaction_data_sg {
        transaction_data: binder_transaction_data {
            code: 42,
            flags: transaction_flags_TF_ONE_WAY,
            target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
            ..binder_transaction_data::default()
        },
        buffers_size: 0,
    };

    device
        .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
        .expect("failed to handle transaction");

    let queued = receiver.proc.lock().command_queue.pop_front().expect("command");
    let Command::OnewayTransaction(transaction_data) = queued.command else {
        panic!("expected oneway transaction");
    };
    let secctx_buffer = transaction_data.buffers.security_context.expect("security_context buffer");
    (memory, secctx_buffer)
}

#[fuchsia::test]
async fn transaction_security_context_fallback_single_nul() {
    spawn_kernel_and_run(async |current_task| {
        let (memory, secctx_buffer) = execute_security_context_transaction(current_task);

        // When SELinux is disabled or no policy is loaded, TXN_SECURITY_CTX transactions
        // must fall back to a single NUL byte. Buffer size is 8-byte aligned; the remaining
        // 7 bytes of alignment padding must remain untouched (0xff).
        assert_eq!(secctx_buffer.length, 8);
        let mut secctx_bytes = [0u8; 8];
        memory
            .read(&mut secctx_bytes, (secctx_buffer.address - BASE_ADDR) as u64)
            .expect("failed to read secctx");
        assert_eq!(secctx_bytes[0], 0);
        assert_eq!(&secctx_bytes[1..], &[0xffu8; 7]);
    })
    .await;
}

#[fuchsia::test]
async fn transaction_security_context_with_selinux_single_nul() {
    const HOOKS_TESTS_BINARY_POLICY: &[u8] = selinux_test_policies::HOOKS_TESTS_POLICY;

    spawn_kernel_with_selinux_and_run(async |current_task, _security_server| {
        security::selinuxfs_load_policy(current_task, HOOKS_TESTS_BINARY_POLICY.to_vec())
            .expect("load policy");

        let (memory, secctx_buffer) = execute_security_context_transaction(current_task);

        // `u:object_r:kernel_t:s0\0` is 23 bytes, rounded up to 24 bytes (8-byte aligned).
        // Verify that exactly one NUL terminator was written and the 24th byte remains
        // untouched (0xff) rather than overwritten by a duplicate NUL byte.
        const EXPECTED_SECCTX: &[u8] = b"u:object_r:kernel_t:s0\0";
        assert_eq!(EXPECTED_SECCTX.len(), 23);
        assert_eq!(secctx_buffer.length, 24);
        let mut secctx_bytes = [0u8; 24];
        memory
            .read(&mut secctx_bytes, (secctx_buffer.address - BASE_ADDR) as u64)
            .expect("failed to read secctx");
        assert_eq!(&secctx_bytes[..EXPECTED_SECCTX.len()], EXPECTED_SECCTX);
        assert_eq!(secctx_bytes[EXPECTED_SECCTX.len()], 0xff);
    })
    .await;
}

#[fuchsia::test]
async fn binder_features_extended_error() {
    spawn_kernel_and_run(async |current_task| {
        current_task
            .lookup_path_from_root("/".into())
            .expect("root")
            .create_node(current_task, "dev".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
            .expect("mkdir dev");
        let dev = current_task.lookup_path_from_root("/dev".into()).expect("lookup dev");
        dev.mount(
            WhatToMount::Fs(
                BinderFs::new_fs(current_task, FileSystemOptions::default()).expect("new_fs"),
            ),
            MountpointFlags::empty(),
        )
        .expect("mount");

        let node = current_task
            .lookup_path_from_root("/dev/features/extended_error".into())
            .expect("lookup extended_error");
        let file = node.entry.open_anonymous(current_task, OpenFlags::RDONLY).expect("open");
        let mut content = VecOutputBuffer::new(16);
        file.read(current_task, &mut content).expect("read");
        let bytes: Vec<u8> = content.into();
        assert_eq!(&bytes, b"1\n");
    })
    .await;
}

#[fuchsia::test]
async fn binder_get_extended_error_ioctl() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let client = BinderProcessFixture::new_current(current_task, &device);

        let ee_addr = map_memory(
            current_task,
            UserAddress::default(),
            std::mem::size_of::<binder_extended_error>() as u64,
        );

        let get_extended_error = || -> binder_extended_error {
            device
                .ioctl(
                    current_task,
                    &client.proc,
                    None,
                    uapi::BINDER_GET_EXTENDED_ERROR,
                    ee_addr.into(),
                    Vec::new(),
                )
                .expect("ioctl BINDER_GET_EXTENDED_ERROR");
            current_task.read_object(UserRef::new(ee_addr)).unwrap()
        };

        // Initially, extended error is BR_OK with param = 0.
        let ee = get_extended_error();
        assert_eq!(ee.command, binder_driver_return_protocol_BR_OK);
        assert_eq!(ee.param, 0);

        // Test Malformed(EINVAL):
        TransactionError::Malformed(errno!(EINVAL)).dispatch(&client.thread).expect("dispatch");
        let ee = get_extended_error();
        assert_eq!(ee.command, binder_driver_return_protocol_BR_FAILED_REPLY);
        assert_eq!(ee.param, -(EINVAL.error_code() as i32));

        // Verify that BINDER_GET_EXTENDED_ERROR reset the error to BR_OK:
        let ee = get_extended_error();
        assert_eq!(ee.command, binder_driver_return_protocol_BR_OK);
        assert_eq!(ee.param, 0);

        // Test Failure(EINVAL):
        TransactionError::Failure(errno!(EINVAL)).dispatch(&client.thread).expect("dispatch");
        let ee = get_extended_error();
        assert_eq!(ee.command, binder_driver_return_protocol_BR_FAILED_REPLY);
        assert_eq!(ee.param, -(EINVAL.error_code() as i32));

        // Test Failure(ENOMEM):
        TransactionError::Failure(errno!(ENOMEM)).dispatch(&client.thread).expect("dispatch");
        let ee = get_extended_error();
        assert_eq!(ee.command, binder_driver_return_protocol_BR_FAILED_REPLY);
        assert_eq!(ee.param, -(ENOMEM.error_code() as i32));

        // Verify that starting a new handle_transaction clears a previously recorded
        // extended_error back to BR_OK when BINDER_GET_EXTENDED_ERROR was not called.
        TransactionError::Failure(errno!(EINVAL)).dispatch(&client.thread).expect("dispatch");
        assert!(client.thread.lock().extended_error.is_some());
        let _ = device.handle_transaction(
            &client.context(current_task),
            &mut Vec::new(),
            binder_transaction_data_sg::default(),
        );
        assert!(client.thread.lock().extended_error.is_none());
        let ee = get_extended_error();
        assert_eq!(ee.command, binder_driver_return_protocol_BR_OK);
        assert_eq!(ee.param, 0);

        // Verify that starting a new handle_reply clears a previously recorded
        // extended_error back to BR_OK when BINDER_GET_EXTENDED_ERROR was not called.
        TransactionError::Failure(errno!(EINVAL)).dispatch(&client.thread).expect("dispatch");
        assert!(client.thread.lock().extended_error.is_some());
        let _ = device.handle_reply(
            &client.context(current_task),
            &mut Vec::new(),
            binder_transaction_data_sg::default(),
        );
        assert!(client.thread.lock().extended_error.is_none());
        let ee = get_extended_error();
        assert_eq!(ee.command, binder_driver_return_protocol_BR_OK);
        assert_eq!(ee.param, 0);

        // Test that null user pointer returns EINVAL:
        let err = device
            .ioctl(
                current_task,
                &client.proc,
                None,
                uapi::BINDER_GET_EXTENDED_ERROR,
                UserAddress::NULL.into(),
                Vec::new(),
            )
            .expect_err("null ptr should fail");
        assert_eq!(err, errno!(EINVAL));
    })
    .await;
}

#[fuchsia::test]
async fn deliver_failed_reply_does_not_override_extended_error() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc_a = BinderProcessFixture::new_current(current_task, &device);
        let proc_b = BinderProcessFixture::new(current_task, &device);
        let trace_id = fuchsia_trace::Id::new();

        let push_sender = |thread_state: &mut BinderThreadState| {
            thread_state.transactions.push(TransactionRole::Sender(TransactionSender {
                target_proc: proc_b.proc.identifier(),
                target_thread: Some(proc_b.thread.tid.clone()),
                is_alive: true,
                target_thread_handle: Some(proc_b.thread.thread.clone()),
                trace_id,
            }));
        };

        // With no error recorded, a failed reply records its extended
        // error.
        {
            let mut thread_a = proc_a.thread.lock();
            assert!(thread_a.extended_error.is_none());
            push_sender(&mut thread_a);
            thread_a.deliver_failed_reply(
                proc_b.proc.identifier(),
                &TransactionError::Failure(errno!(ENOMEM)),
                trace_id,
            );
            let ee = thread_a.extended_error.expect("extended error recorded");
            assert_eq!(ee.command, binder_driver_return_protocol_BR_FAILED_REPLY);
            assert_eq!(ee.param, -(ENOMEM.error_code() as i32));
        }

        // An error that is already recorded is not overridden by a later
        // failed reply.
        {
            let mut thread_a = proc_a.thread.lock();
            push_sender(&mut thread_a);
            thread_a.deliver_failed_reply(
                proc_b.proc.identifier(),
                &TransactionError::Dead(None),
                trace_id,
            );
            let ee = thread_a.extended_error.expect("extended error recorded");
            assert_eq!(ee.command, binder_driver_return_protocol_BR_FAILED_REPLY);
            assert_eq!(ee.param, -(ENOMEM.error_code() as i32));
        }

        // Once reset, the next failed reply is recorded again.
        {
            let mut thread_a = proc_a.thread.lock();
            thread_a.reset_extended_error();
            assert!(thread_a.extended_error.is_none());
            push_sender(&mut thread_a);
            thread_a.deliver_failed_reply(
                proc_b.proc.identifier(),
                &TransactionError::Dead(None),
                trace_id,
            );
            let ee = thread_a.extended_error.expect("extended error recorded");
            assert_eq!(ee.command, uapi::binder_driver_return_protocol_BR_DEAD_REPLY);
            assert_eq!(ee.param, 0);
        }
    })
    .await;
}

fn assert_dead_einval_reply(
    device: &BinderDevice,
    client: &BinderProcessFixture,
    current_task: &CurrentTask,
    transaction: binder_transaction_data_sg,
) {
    let err = device
        .handle_transaction(&client.context(current_task), &mut Vec::new(), transaction)
        .expect_err("expected Dead(Some(EINVAL))");
    assert_eq!(err, TransactionError::Dead(Some(errno!(EINVAL))));

    err.dispatch(&client.thread).expect("dispatch");
    assert_matches!(
        client.thread.lock().command_queue.pop_front(),
        Some(QueuedCommand { command: Command::DeadReply, .. })
    );
    let ee = client.thread.lock().take_extended_error().expect("extended error");
    assert_eq!(ee.command, binder_driver_return_protocol_BR_DEAD_REPLY);
    assert_eq!(ee.param, -(EINVAL.error_code() as i32));
}

#[fuchsia::test]
async fn missing_context_manager_returns_esrch_and_dead_reply() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let client = BinderProcessFixture::new_current(current_task, &device);

        assert_eq!(
            device.get_context_manager(&current_task).expect_err("expected ESRCH"),
            errno!(ESRCH)
        );
        assert_dead_einval_reply(
            &device,
            &client,
            current_task,
            binder_transaction_data_sg::default(),
        );
    })
    .await;
}

async fn run_dead_handle_transaction_test(drop_owner: bool) {
    spawn_kernel_and_run(async move |current_task| {
        let device = BinderDevice::default();
        let client = BinderProcessFixture::new_current(current_task, &device);
        let mut owner = BinderProcessFixture::new(current_task, &device);

        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&owner.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        let _kept_owner = if drop_owner {
            std::mem::drop(owner);
            None
        } else {
            // Simulate process teardown where `BinderProcess` still upgrades but has no
            // running task left.
            if let Some(task) = owner.task.take() {
                task.write().set_exiting(ExitStatus::Exit(0));
            }
            assert!(owner.proc.get_task().is_none());
            Some(owner)
        };

        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        assert_dead_einval_reply(&device, &client, current_task, transaction);
    })
    .await;
}

#[fuchsia::test]
async fn transaction_to_dead_handle_returns_einval_and_dead_reply() {
    run_dead_handle_transaction_test(true).await;
}

#[fuchsia::test]
async fn transaction_to_exiting_process_returns_einval_and_dead_reply() {
    run_dead_handle_transaction_test(false).await;
}

#[fuchsia::test]
async fn reply_with_empty_stack_returns_eproto_and_failed_reply() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let thread_owner = BinderProcessFixture::new_current(current_task, &device);
        let reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 42,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        let err = device
            .handle_reply(&thread_owner.context(current_task), &mut Vec::new(), reply)
            .expect_err("expected EPROTO");
        assert_eq!(err, TransactionError::Malformed(errno!(EPROTO)));

        err.dispatch(&thread_owner.thread).expect("dispatch");
        assert_matches!(
            thread_owner.thread.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::FailedReply, .. })
        );
        let ee = thread_owner.thread.lock().take_extended_error().expect("extended error");
        assert_eq!(ee.command, binder_driver_return_protocol_BR_FAILED_REPLY);
        assert_eq!(ee.param, -(EPROTO.error_code() as i32));
    })
    .await;
}

#[fuchsia::test]
async fn test_available_threads_mru_and_deferred_swap_notify() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let receiver = BinderProcessFixture::new(current_task, &device);
        receiver.proc.lock().max_thread_count = 4;
        receiver.thread.lock().registration = RegistrationState::Main;

        let clone_flags = (starnix_uapi::CLONE_VM
            | starnix_uapi::CLONE_THREAD
            | starnix_uapi::CLONE_SIGHAND
            | starnix_uapi::CLONE_FILES) as u64;
        let aux_task = receiver.task().clone_task_for_test(clone_flags, None);
        let aux_thread =
            receiver.proc.find_or_register_thread(&aux_task.task).expect("register aux thread");
        {
            let mut proc_state = receiver.proc.lock();
            let mut thread_state = aux_thread.lock();
            thread_state
                .handle_looper_registration(&mut proc_state, RegistrationState::Auxiliary)
                .expect("register auxiliary looper");
        }

        // Park `receiver.thread` (oldest) then `aux_thread` (newest).
        let oldest_guard = receiver.thread.lock().begin_wait();
        let newest_guard = aux_thread.lock().begin_wait();
        assert!(receiver.thread.lock().is_available());
        assert!(aux_thread.lock().is_available());

        // `AvailableThreads` is an MRU stack: a plain enqueue (`defer_notify = false`) pops the
        // newest parked thread first and notifies it immediately, followed by the oldest parked
        // thread on the second plain enqueue.
        let selected_first = receiver
            .proc
            .enqueue_command(Command::DeadBinder(1).into())
            .expect("first plain enqueue selects newest parked thread");
        let selected_second = receiver
            .proc
            .enqueue_command(Command::DeadBinder(2).into())
            .expect("second plain enqueue selects oldest parked thread");
        assert_eq!(selected_first.tid, aux_thread.tid);
        assert_eq!(selected_second.tid, receiver.thread.tid);
        assert_eq!(newest_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert_eq!(oldest_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert!(matches!(
            aux_thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::DeadBinder(1))
        ));
        assert!(matches!(
            receiver.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::DeadBinder(2))
        ));
        assert!(receiver.proc.available_threads.is_empty());

        // Re-park `receiver.thread` (oldest) then `aux_thread` (newest).
        let oldest_guard = receiver.thread.lock().begin_wait();
        let newest_guard = aux_thread.lock().begin_wait();

        // A staged swap enqueue (`defer_notify = true`) also pops MRU (`aux_thread`), with
        // `command_event` notification deferred for `zx_futex_swap`, leaving `receiver.thread`
        // for the next enqueue.
        let caller_event = starnix_sync::InterruptibleEvent::new();
        let mut caller_guard = caller_event.begin_wait();
        let (selected_swap, deferred) = receiver
            .proc
            .enqueue_command_for_swap(Command::DeadBinder(3).into(), Some(&mut caller_guard))
            .expect("swap enqueue selects newest parked thread");
        let selected_rem = receiver
            .proc
            .enqueue_command(Command::DeadBinder(4).into())
            .expect("plain enqueue selects remaining oldest thread");
        assert!(deferred);
        assert_eq!(selected_swap.tid, aux_thread.tid);
        assert_eq!(selected_rem.tid, receiver.thread.tid);
        selected_swap.command_event.notify();
        assert_eq!(newest_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert_eq!(oldest_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert!(matches!(
            aux_thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::DeadBinder(3))
        ));
        assert!(matches!(
            receiver.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::DeadBinder(4))
        ));
        assert!(receiver.proc.available_threads.is_empty());

        drop(selected_first);
        drop(selected_second);
        drop(selected_swap);
        drop(selected_rem);
        aux_thread.release(&receiver.kernel);
        receiver.proc.unregister_thread(&receiver.kernel, &aux_task.tid);
        aux_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

fn register_handle_for_test(
    sender: &BinderProcessFixture,
    receiver: &BinderProcessFixture,
) -> Handle {
    const TARGET_OBJ_ADDR: UserAddress = UserAddress::const_from(0x01);
    let (_, target_guard) =
        register_binder_object(&receiver.proc, TARGET_OBJ_ADDR, (TARGET_OBJ_ADDR + 1u64).unwrap());
    sender
        .proc
        .lock()
        .handles
        .insert_for_transaction(target_guard, &mut RefCountActions::default_released())
}

fn make_empty_tx_sg(target_handle: Handle, code: u32) -> binder_transaction_data_sg {
    binder_transaction_data_sg {
        transaction_data: binder_transaction_data {
            code,
            target: binder_transaction_data__bindgen_ty_1 { handle: target_handle.into() },
            ..binder_transaction_data::default()
        },
        buffers_size: 0,
    }
}

fn read_two_br_commands(current_task: &CurrentTask, addr: UserAddress) -> [u32; 2] {
    let mut cmds = [0u32; 2];
    current_task.read_memory_to_slice(addr, cmds.as_mut_bytes()).expect("read returned commands");
    cmds
}

#[fuchsia::test]
async fn test_swap_call_staging_and_immediate_reply_wake() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        receiver.thread.lock().registration = RegistrationState::Main;

        let make_tx_cmd = || {
            QueuedCommand::new(
                Command::Transaction {
                    sender: WeakBinderPeer::new(&sender.proc, &sender.thread),
                    data: TransactionData {
                        peer_pid: Some(sender.proc.key.clone()),
                        peer_tid: sender.thread.tid.clone(),
                        peer_euid: current_task.current_creds().euid,
                        object: FlatBinderObject::Remote { handle: Handle::ContextManager },
                        code: 1,
                        flags: 0,
                        buffers: TransactionBuffers::default(),
                    },
                },
                fuchsia_trace::Id::new(),
            )
        };

        // 1. Pool thread waiting => `prepare_swap_call` selects it with deferred notify.
        let wait_guard = receiver.thread.lock().begin_wait();
        let mut sender_wait_guard = sender.thread.lock().begin_wait();
        assert!(
            BinderProcess::prepare_swap_call(
                &sender.thread,
                &mut sender_wait_guard,
                StagedSwapCall {
                    target_proc: receiver.proc.weak_self.clone(),
                    target_thread: None,
                    target_thread_tid: None,
                    queued: make_tx_cmd(),
                    expected_len: 1,
                },
            )
            .0
            .is_some()
        );
        drop(sender_wait_guard);
        receiver.thread.command_event.notify();
        assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert!(matches!(
            receiver.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::Transaction { .. })
        ));

        // 2. When `allow_swap_staging == true` and nothing precedes `BR_TRANSACTION_COMPLETE`,
        // `handle_transaction` stages a `StagedSwapCall` on `OperationContext`; when
        // `allow_swap_staging == false`, it dispatches immediately.
        let target_handle = register_handle_for_test(&sender, &receiver);
        let tx_input = make_empty_tx_sg(target_handle, 2);

        let ctx_staged = sender.context(current_task);
        ctx_staged.set_allow_swap_staging(true);
        let wait_guard_staged = receiver.thread.lock().begin_wait();
        device
            .handle_transaction(&ctx_staged, &mut Vec::new(), tx_input)
            .expect("handle_transaction staged");
        assert!(matches!(
            ctx_staged.take_staged_swap(),
            Some(StagedSwap::Call(StagedSwapCall {
                queued: QueuedCommand { command: Command::Transaction { .. }, .. },
                ..
            }))
        ));
        receiver.thread.command_event.notify();
        assert_eq!(wait_guard_staged.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        receiver.proc.available_threads.remove(&receiver.thread.weak_self);
        let _ = sender.thread.lock().command_queue.pop_front();
        let _ = sender.thread.lock().transactions.pop();

        let ctx_immediate = sender.context(current_task);
        let wait_guard_immediate = receiver.thread.lock().begin_wait();
        device
            .handle_transaction(&ctx_immediate, &mut Vec::new(), tx_input)
            .expect("handle_transaction immediate");
        assert!(!ctx_immediate.has_staged_swap_call());
        assert_eq!(wait_guard_immediate.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert!(matches!(
            receiver.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::Transaction { .. })
        ));
        let _ = sender.thread.lock().command_queue.pop_front();
        let _ = sender.thread.lock().transactions.pop();

        // 3. Known target thread + waiting server thread => `prepare_swap_call` returns target;
        // no waiting pool thread => falls back to process queue and returns `None`.
        let wait_guard = receiver.thread.lock().begin_wait();
        let mut sender_wait_guard = sender.thread.lock().begin_wait();
        assert!(
            BinderProcess::prepare_swap_call(
                &sender.thread,
                &mut sender_wait_guard,
                StagedSwapCall {
                    target_proc: receiver.proc.weak_self.clone(),
                    target_thread: Some(receiver.thread.weak_self.clone()),
                    target_thread_tid: Some(receiver.thread.tid.clone()),
                    queued: make_tx_cmd(),
                    expected_len: 1,
                },
            )
            .0
            .is_some()
        );
        drop(sender_wait_guard);
        receiver.thread.command_event.notify();
        assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert!(matches!(
            receiver.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::Transaction { .. })
        ));

        let mut sender_wait_guard = sender.thread.lock().begin_wait();
        assert!(
            BinderProcess::prepare_swap_call(
                &sender.thread,
                &mut sender_wait_guard,
                StagedSwapCall {
                    target_proc: receiver.proc.weak_self.clone(),
                    target_thread: None,
                    target_thread_tid: None,
                    queued: make_tx_cmd(),
                    expected_len: 1,
                },
            )
            .0
            .is_none()
        );
        drop(sender_wait_guard);
        assert!(matches!(
            receiver.proc.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::Transaction { .. })
        ));

        // 4. `handle_reply` notifies `sender` immediately and queues `TransactionComplete` on
        // `receiver` for its read buffer.
        let read_buf_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let sender_wait = sender.thread.lock().begin_wait();
        sender.thread.lock().transactions.push(TransactionRole::Sender(TransactionSender {
            target_proc: receiver.proc.identifier(),
            target_thread: Some(receiver.thread.tid.clone()),
            is_alive: true,
            target_thread_handle: Some(receiver.thread.thread.clone()),
            trace_id: fuchsia_trace::Id::new(),
        }));
        receiver.thread.lock().transactions.push(TransactionRole::Receiver {
            peer: WeakBinderPeer::new(&sender.proc, &sender.thread),
            trace_id: fuchsia_trace::Id::new(),
        });
        let reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 7,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_reply(&receiver.context(current_task), &mut Vec::new(), reply)
            .expect("handle_reply");
        assert_eq!(sender_wait.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        let bytes_read = device
            .handle_thread_read(
                &receiver.context(current_task),
                &UserBuffer { address: read_buf_addr, length: *PAGE_SIZE as usize },
            )
            .expect("read BR_TRANSACTION_COMPLETE");
        assert_eq!(bytes_read, std::mem::size_of::<u32>());
        assert!(receiver.thread.lock().transactions.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn test_write_buffer_only_stages_final_command() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        receiver.thread.lock().registration = RegistrationState::Main;

        let target_handle: u32 = register_handle_for_test(&sender, &receiver).into();

        // Park `receiver.thread` so `available_threads` is non-empty when the write starts.
        let wait_guard = receiver.thread.lock().begin_wait();
        assert!(receiver.thread.lock().is_available());

        // Pack `[BC_TRANSACTION (2-way, code 11), BC_TRANSACTION (2-way, code 22)]` into a
        // single write buffer and drive `handle_thread_write` one command at a time with
        // `will_read_and_write == true`, so only the final command may be staged.
        let mut write_data = vec![];
        for code in [11, 22] {
            write_data.extend(uapi::binder_driver_command_protocol_BC_TRANSACTION.as_bytes());
            write_data.extend(struct_with_union_into_bytes!(binder_transaction_data {
                target.handle: target_handle,
                cookie: 0,
                code: code,
                flags: 0,
                sender_pid: 0,
                sender_euid: 0,
                data_size: 0,
                offsets_size: 0,
                data.ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1::default(),
            }));
        }

        let write_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        current_task.write_memory(write_buffer_addr, &write_data).expect("write commands");

        let ctx = sender.context(current_task);
        let flush_guard = ctx.flush_guard();
        let mut cursor =
            UserMemoryCursor::new(ctx.memory_accessor, write_buffer_addr, write_data.len() as u64)
                .expect("UserMemoryCursor::new");
        let write_one = |cursor: &mut UserMemoryCursor| {
            let mut actions = RefCountActions::default();
            release_after!(actions, (), {
                device.handle_thread_write(
                    &ctx,
                    &mut (&mut Vec::new()).into_resolved(current_task),
                    cursor,
                    &mut actions,
                    /* will_read_and_write */ true,
                    /* increments_refcount */ false,
                )
            })
        };

        // Command 1 is NOT the final command in the write buffer: it must not be staged, and
        // must have been dispatched immediately onto the parked `receiver.thread`.
        assert_eq!(
            write_one(&mut cursor).expect("Command 1"),
            uapi::binder_driver_command_protocol_BC_TRANSACTION
        );
        assert!(!cursor.is_at_end());
        assert!(!ctx.has_staged_swap_call());
        assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert_matches!(
            receiver.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::Transaction { data, .. }) if data.code == 11
        );

        // Read Command 1's `BR_TRANSACTION_COMPLETE` and park `receiver.thread` again, so the
        // final command passes the other staging gates.
        assert_matches!(
            sender.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::TwoWayTransactionComplete)
        );
        let wait_guard = receiver.thread.lock().begin_wait();
        assert!(receiver.thread.lock().is_available());

        // The final command in the write buffer is staged for `handle_thread_read`.
        assert_eq!(
            write_one(&mut cursor).expect("Command 2"),
            uapi::binder_driver_command_protocol_BC_TRANSACTION
        );
        assert!(cursor.is_at_end());
        assert!(ctx.has_staged_swap_call());
        assert!(receiver.thread.lock().command_queue.is_empty());

        // Dropping `StagedSwapFlushGuard` dispatches the staged call onto `receiver.thread`.
        drop(flush_guard);
        assert!(!ctx.has_staged_swap_call());
        assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert_matches!(
            receiver.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::Transaction { data, .. }) if data.code == 22
        );
        assert!(receiver.proc.lock().command_queue.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn test_staged_swap_call_dead_target_process_generates_dead_reply() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let read_buf_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);

        // 1. Target process released while call is staged => `handle_thread_read`
        // (`prepare_swap_call`) generates `BR_DEAD_REPLY` instead of blocking forever.
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        receiver.thread.lock().registration = RegistrationState::Main;
        let tx_input = make_empty_tx_sg(register_handle_for_test(&sender, &receiver), 101);

        let ctx = sender.context(current_task);
        ctx.set_allow_swap_staging(true);
        let wait_guard = receiver.thread.lock().begin_wait();
        device
            .handle_transaction(&ctx, &mut Vec::new(), tx_input)
            .expect("stage 2-way transaction");
        assert!(ctx.has_staged_swap_call());

        drop(wait_guard);
        drop(receiver);

        let bytes_read = device
            .handle_thread_read(
                &ctx,
                &UserBuffer { address: read_buf_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read returns BR_TRANSACTION_COMPLETE + BR_DEAD_REPLY");
        assert_eq!(bytes_read, 2 * std::mem::size_of::<u32>());
        assert_eq!(
            read_two_br_commands(current_task, read_buf_addr),
            [
                uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE,
                uapi::binder_driver_return_protocol_BR_DEAD_REPLY,
            ]
        );
        assert!(sender.thread.lock().transactions.is_empty());

        // 2. Target process released while call is staged => `StagedSwapFlushGuard` drop
        // (`flush_active_swap_call`) generates `Command::DeadReply` and pops `Sender`.
        let receiver2 = BinderProcessFixture::new_current(current_task, &device);
        receiver2.thread.lock().registration = RegistrationState::Main;
        let tx_input2 = make_empty_tx_sg(register_handle_for_test(&sender, &receiver2), 102);

        let ctx2 = sender.context(current_task);
        ctx2.set_allow_swap_staging(true);
        let flush_guard2 = ctx2.flush_guard();
        let wait_guard2 = receiver2.thread.lock().begin_wait();
        device
            .handle_transaction(&ctx2, &mut Vec::new(), tx_input2)
            .expect("stage second 2-way transaction");
        assert!(ctx2.has_staged_swap_call());

        drop(wait_guard2);
        drop(receiver2);
        drop(flush_guard2);

        assert!(sender.thread.lock().transactions.is_empty());
        assert_matches!(
            sender.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::TwoWayTransactionComplete)
        );
        assert_matches!(
            sender.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::DeadReply)
        );
    })
    .await;
}

#[fuchsia::test]
async fn test_staged_swap_call_dead_target_thread_generates_dead_reply() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        receiver.proc.lock().max_thread_count = 4;
        receiver.thread.lock().registration = RegistrationState::Main;
        let read_buf_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let tx_input = make_empty_tx_sg(register_handle_for_test(&sender, &receiver), 201);

        let clone_flags = (starnix_uapi::CLONE_VM
            | starnix_uapi::CLONE_THREAD
            | starnix_uapi::CLONE_SIGHAND
            | starnix_uapi::CLONE_FILES) as u64;

        // 1. Thread-targeted nested call whose target thread is released while staged =>
        // `handle_thread_read` (`prepare_swap_call`) generates `BR_DEAD_REPLY` without
        // blocking and frees the staged transaction buffer (`active_transactions` is empty).
        let aux_task = receiver.task().clone_task_for_test(clone_flags, None);
        let aux_thread =
            receiver.proc.find_or_register_thread(&aux_task.task).expect("register aux thread");
        sender.thread.lock().transactions.push(TransactionRole::Receiver {
            peer: WeakBinderPeer::new(&receiver.proc, &aux_thread),
            trace_id: fuchsia_trace::Id::new(),
        });

        let ctx = sender.context(current_task);
        ctx.set_allow_swap_staging(true);
        device
            .handle_transaction(&ctx, &mut Vec::new(), tx_input)
            .expect("stage nested thread-targeted transaction");
        assert!(ctx.has_staged_swap_call());
        assert!(receiver.proc.lock().active_transactions.values().any(|t| t.is_pending));

        aux_thread.release(&receiver.kernel);
        receiver.proc.unregister_thread(&receiver.kernel, &aux_task.tid);
        aux_task.write().set_exiting(ExitStatus::Exit(0));

        let bytes_read = device
            .handle_thread_read(
                &ctx,
                &UserBuffer { address: read_buf_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read returns BR_TRANSACTION_COMPLETE + BR_DEAD_REPLY");
        assert_eq!(bytes_read, 2 * std::mem::size_of::<u32>());
        assert_eq!(
            read_two_br_commands(current_task, read_buf_addr),
            [
                uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE,
                uapi::binder_driver_return_protocol_BR_DEAD_REPLY,
            ]
        );
        assert_eq!(sender.thread.lock().transactions.len(), 1);
        assert!(receiver.proc.lock().active_transactions.is_empty());
        sender.thread.lock().transactions.clear();

        // 2. Same scenario via `StagedSwapFlushGuard` drop (`flush_active_swap_call`).
        let aux_task2 = receiver.task().clone_task_for_test(clone_flags, None);
        let aux_thread2 =
            receiver.proc.find_or_register_thread(&aux_task2.task).expect("register aux thread 2");
        sender.thread.lock().transactions.push(TransactionRole::Receiver {
            peer: WeakBinderPeer::new(&receiver.proc, &aux_thread2),
            trace_id: fuchsia_trace::Id::new(),
        });

        let ctx2 = sender.context(current_task);
        ctx2.set_allow_swap_staging(true);
        let flush_guard2 = ctx2.flush_guard();
        device
            .handle_transaction(&ctx2, &mut Vec::new(), tx_input)
            .expect("stage second nested thread-targeted transaction");
        assert!(ctx2.has_staged_swap_call());
        assert!(receiver.proc.lock().active_transactions.values().any(|t| t.is_pending));

        aux_thread2.release(&receiver.kernel);
        receiver.proc.unregister_thread(&receiver.kernel, &aux_task2.tid);
        aux_task2.write().set_exiting(ExitStatus::Exit(0));
        drop(flush_guard2);

        assert_eq!(sender.thread.lock().transactions.len(), 1);
        assert!(receiver.proc.lock().active_transactions.is_empty());
        assert_matches!(
            sender.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::TwoWayTransactionComplete)
        );
        assert_matches!(
            sender.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::DeadReply)
        );
    })
    .await;
}

#[fuchsia::test]
async fn test_staged_swap_call_dead_target_thread_closes_undelivered_fds() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        receiver.proc.lock().max_thread_count = 4;
        receiver.thread.lock().registration = RegistrationState::Main;
        let read_buf_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let target_handle = register_handle_for_test(&sender, &receiver);

        // Open a file in the sender and send it as a plain `BINDER_TYPE_FD` object.
        let file = PanickingFile::new_file(current_task);
        let sender_fd = current_task.add_file(file, FdFlags::CLOEXEC).expect("add file");
        let data_bytes = struct_with_union_into_bytes!(binder_fd_object {
            hdr.type_: BINDER_TYPE_FD,
            pad_flags: 0,
            cookie: 0,
            __bindgen_anon_1.fd: sender_fd.raw() as u32,
        });
        let data_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let offsets_addr = (data_addr
            + current_task.write_memory(data_addr, &data_bytes).expect("write fd object"))
        .unwrap();
        let offset_zero: binder_uintptr_t = 0;
        current_task.write_object(UserRef::new(offsets_addr), &offset_zero).expect("write offsets");
        let tx_input = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 301,
                target: binder_transaction_data__bindgen_ty_1 { handle: target_handle.into() },
                data_size: data_bytes.len() as u64,
                offsets_size: std::mem::size_of::<binder_uintptr_t>() as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        // Stage a thread-targeted nested call carrying the fd, as in
        // `test_staged_swap_call_dead_target_thread_generates_dead_reply`.
        let clone_flags = (starnix_uapi::CLONE_VM
            | starnix_uapi::CLONE_THREAD
            | starnix_uapi::CLONE_SIGHAND
            | starnix_uapi::CLONE_FILES) as u64;
        let aux_task = receiver.task().clone_task_for_test(clone_flags, None);
        let aux_thread =
            receiver.proc.find_or_register_thread(&aux_task.task).expect("register aux thread");
        sender.thread.lock().transactions.push(TransactionRole::Receiver {
            peer: WeakBinderPeer::new(&receiver.proc, &aux_thread),
            trace_id: fuchsia_trace::Id::new(),
        });

        let receiver_fds_before = receiver.task().files().get_all_fds();
        let ctx = sender.context(current_task);
        ctx.set_allow_swap_staging(true);
        device
            .handle_transaction(&ctx, &mut Vec::new(), tx_input)
            .expect("stage nested thread-targeted transaction with fd");
        assert!(ctx.has_staged_swap_call());
        // The fd is installed in the receiver before the transaction is staged.
        assert_eq!(receiver.task().files().get_all_fds().len(), receiver_fds_before.len() + 1);

        // Release the target thread while the call is staged, so `BR_TRANSACTION` is never
        // delivered to the receiver.
        aux_thread.release(&receiver.kernel);
        receiver.proc.unregister_thread(&receiver.kernel, &aux_task.tid);
        aux_task.write().set_exiting(ExitStatus::Exit(0));

        let bytes_read = device
            .handle_thread_read(
                &ctx,
                &UserBuffer { address: read_buf_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read returns BR_TRANSACTION_COMPLETE + BR_DEAD_REPLY");
        assert_eq!(bytes_read, 2 * std::mem::size_of::<u32>());
        assert_eq!(
            read_two_br_commands(current_task, read_buf_addr),
            [
                uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE,
                uapi::binder_driver_return_protocol_BR_DEAD_REPLY,
            ]
        );
        assert!(receiver.proc.lock().active_transactions.is_empty());
        // The fd installed for the undelivered transaction must have been closed.
        assert_eq!(receiver.task().files().get_all_fds(), receiver_fds_before);
        sender.thread.lock().transactions.clear();
    })
    .await;
}

#[fuchsia::test]
async fn test_staged_swap_call_closed_target_process_closes_undelivered_fds() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        // The receiver's `BinderProcess` shares `current_task`'s thread group, which outlives
        // it, as when the target closes /dev/binder while its process keeps running.
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        receiver.thread.lock().registration = RegistrationState::Main;
        let read_buf_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let target_handle = register_handle_for_test(&sender, &receiver);

        // Open a file in the sender and send it as a plain `BINDER_TYPE_FD` object.
        let file = PanickingFile::new_file(current_task);
        let sender_fd = current_task.add_file(file, FdFlags::CLOEXEC).expect("add file");
        let data_bytes = struct_with_union_into_bytes!(binder_fd_object {
            hdr.type_: BINDER_TYPE_FD,
            pad_flags: 0,
            cookie: 0,
            __bindgen_anon_1.fd: sender_fd.raw() as u32,
        });
        let data_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let offsets_addr = (data_addr
            + current_task.write_memory(data_addr, &data_bytes).expect("write fd object"))
        .unwrap();
        let offset_zero: binder_uintptr_t = 0;
        current_task.write_object(UserRef::new(offsets_addr), &offset_zero).expect("write offsets");
        let tx_input = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 302,
                target: binder_transaction_data__bindgen_ty_1 { handle: target_handle.into() },
                data_size: data_bytes.len() as u64,
                offsets_size: std::mem::size_of::<binder_uintptr_t>() as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        let fds_before = current_task.files().get_all_fds();
        let ctx = sender.context(current_task);
        ctx.set_allow_swap_staging(true);
        let wait_guard = receiver.thread.lock().begin_wait();
        device
            .handle_transaction(&ctx, &mut Vec::new(), tx_input)
            .expect("stage 2-way transaction with fd");
        assert!(ctx.has_staged_swap_call());
        // The fd is installed in the receiver before the transaction is staged.
        assert_eq!(current_task.files().get_all_fds().len(), fds_before.len() + 1);

        // Release the receiver's `BinderProcess` while the call is staged, so `BR_TRANSACTION`
        // is never delivered and `prepare_swap_call` finds no target process.
        drop(wait_guard);
        drop(receiver);

        let bytes_read = device
            .handle_thread_read(
                &ctx,
                &UserBuffer { address: read_buf_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read returns BR_TRANSACTION_COMPLETE + BR_DEAD_REPLY");
        assert_eq!(bytes_read, 2 * std::mem::size_of::<u32>());
        assert_eq!(
            read_two_br_commands(current_task, read_buf_addr),
            [
                uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE,
                uapi::binder_driver_return_protocol_BR_DEAD_REPLY,
            ]
        );
        // The fd installed for the undelivered transaction must have been closed by
        // `TransactionState::release`, since its thread group is still alive.
        assert_eq!(current_task.files().get_all_fds(), fds_before);
    })
    .await;
}

#[fuchsia::test]
async fn test_deferred_reply_swap_staging_and_flush() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);
        receiver.thread.lock().registration = RegistrationState::Main;
        let read_buf_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);

        let push_pair = |sender: &BinderProcessFixture, receiver: &BinderProcessFixture| {
            sender.thread.lock().transactions.push(TransactionRole::Sender(TransactionSender {
                target_proc: receiver.proc.identifier(),
                target_thread: Some(receiver.thread.tid.clone()),
                is_alive: true,
                target_thread_handle: Some(receiver.thread.thread.clone()),
                trace_id: fuchsia_trace::Id::new(),
            }));
            receiver.thread.lock().transactions.push(TransactionRole::Receiver {
                peer: WeakBinderPeer::new(&sender.proc, &sender.thread),
                trace_id: fuchsia_trace::Id::new(),
            });
        };

        let deferred_reply = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 77,
                flags: transaction_flags_TF_DEFER_COMPLETE,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        // 1. `TF_DEFER_COMPLETE` reply with `allow_swap_staging == true` stages `sender`'s
        // wake without notifying yet; dropping `StagedSwapFlushGuard` flushes it.
        push_pair(&sender, &receiver);
        let sender_wait = sender.thread.lock().begin_wait();
        let ctx = receiver.context(current_task);
        ctx.set_allow_swap_staging(true);
        let flush_guard = ctx.flush_guard();
        device.handle_reply(&ctx, &mut Vec::new(), deferred_reply).expect("handle_reply staged");
        assert!(ctx.has_staged_swap_reply());
        assert!(sender.thread.command_event.is_waiting());
        drop(flush_guard);
        assert!(!ctx.has_staged_swap_reply());
        assert_eq!(sender_wait.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert_matches!(
            sender.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::Reply(data)) if data.code == 77
        );
        let _ = sender.thread.lock().transactions.pop();
        let _ = receiver.thread.lock().command_queue.pop_front();

        // 2. When `handle_thread_read` returns `BR_SPAWN_LOOPER` after a staged deferred
        // reply, it flushes the staged reply wake before returning.
        receiver.proc.lock().max_thread_count = 2;
        push_pair(&sender, &receiver);
        let sender_wait = sender.thread.lock().begin_wait();
        let ctx_spawn = receiver.context(current_task);
        ctx_spawn.set_allow_swap_staging(true);
        device
            .handle_reply(&ctx_spawn, &mut Vec::new(), deferred_reply)
            .expect("handle_reply staged before SpawnLooper");
        assert!(ctx_spawn.has_staged_swap_reply());
        let bytes_read = device
            .handle_thread_read(
                &ctx_spawn,
                &UserBuffer { address: read_buf_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read returns BR_TRANSACTION_COMPLETE + BR_SPAWN_LOOPER");
        assert_eq!(bytes_read, 2 * std::mem::size_of::<u32>());
        assert_eq!(
            read_two_br_commands(current_task, read_buf_addr),
            [
                uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE,
                uapi::binder_driver_return_protocol_BR_SPAWN_LOOPER,
            ]
        );
        assert!(!ctx_spawn.has_staged_swap_reply());
        assert_eq!(sender_wait.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert_matches!(
            sender.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::Reply(data)) if data.code == 77
        );
        let _ = sender.thread.lock().transactions.pop();
        receiver.proc.lock().max_thread_count = 0;

        // 3. `[BC_ACQUIRE, BC_REPLY(TF_DEFER_COMPLETE)]` in a single `BINDER_WRITE_READ` with
        // a read buffer does not defer the reply or block waiting for the next command.
        let target_handle: u32 = register_handle_for_test(&receiver, &sender).into();
        push_pair(&sender, &receiver);
        let sender_wait = sender.thread.lock().begin_wait();
        let mut write_data = vec![];
        write_data.extend(uapi::binder_driver_command_protocol_BC_ACQUIRE.as_bytes());
        write_data.extend(target_handle.as_bytes());
        write_data.extend(uapi::binder_driver_command_protocol_BC_REPLY.as_bytes());
        write_data.extend(struct_with_union_into_bytes!(binder_transaction_data {
            target.handle: 0,
            cookie: 0,
            code: 88,
            flags: transaction_flags_TF_DEFER_COMPLETE,
            sender_pid: 0,
            sender_euid: 0,
            data_size: 0,
            offsets_size: 0,
            data.ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1::default(),
        }));
        let write_buf_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        current_task.write_memory(write_buf_addr, &write_data).expect("write commands");
        let write_read_addr = map_object_anywhere(
            current_task,
            &binder_write_read {
                write_size: write_data.len() as u64,
                write_buffer: write_buf_addr.ptr() as u64,
                read_size: *PAGE_SIZE,
                read_buffer: read_buf_addr.ptr() as u64,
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
        assert_eq!(sender_wait.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        let write_read = current_task
            .read_object(UserRef::<binder_write_read>::new(write_read_addr))
            .expect("read binder_write_read");
        assert_eq!(write_read.read_consumed, std::mem::size_of::<u32>() as u64);
        let returned_cmd: u32 = current_task
            .read_object(UserRef::new(read_buf_addr))
            .expect("read BR_TRANSACTION_COMPLETE");
        assert_eq!(returned_cmd, uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE);
        assert_matches!(
            sender.thread.lock().command_queue.pop_front().map(|q| q.command),
            Some(Command::Reply(data)) if data.code == 88
        );
        let _ = sender.thread.lock().transactions.pop();
    })
    .await;
}

const SELINUX_UNCONFINED_CTX: &CStr = c"system_u:unconfined_r:unconfined_t:s0";
const SELINUX_DENIED_CTX: &CStr = c"source_u:source_r:source_t:s0";

fn load_enforcing_minimal_policy(current_task: &CurrentTask) {
    let security_server = security::testing::security_server(&current_task.kernel().security_state)
        .expect("SELinux must be enabled");
    security_server.set_enforcing(true);
    security::selinuxfs_load_policy(current_task, selinux_test_policies::MINIMAL_POLICY.to_vec())
        .expect("load minimal policy");
}

fn assert_failed_eperm_transaction(
    device: &BinderDevice,
    sender: &BinderProcessFixture,
    current_task: &CurrentTask,
    transaction: binder_transaction_data_sg,
) {
    let err = device
        .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
        .expect_err("expected Failure(EPERM)");
    assert_eq!(err, TransactionError::Failure(errno!(EPERM)));

    err.dispatch(&sender.thread).expect("dispatch");
    assert_matches!(
        sender.thread.lock().command_queue.pop_front(),
        Some(QueuedCommand { command: Command::FailedReply, .. })
    );
    let ee = sender.thread.lock().take_extended_error().expect("extended error");
    assert_eq!(ee.command, binder_driver_return_protocol_BR_FAILED_REPLY);
    assert_eq!(ee.param, -(EPERM.error_code() as i32));
}

fn make_object_tx_sg(
    task: &CurrentTask,
    target_handle: Handle,
    code: u32,
    data_bytes: &[u8],
    offsets: &[binder_uintptr_t],
    buffers_size: u64,
) -> binder_transaction_data_sg {
    let data_addr = map_memory(task, UserAddress::default(), *PAGE_SIZE);
    let offsets_addr = (data_addr
        + task.write_memory(data_addr, data_bytes).expect("write transaction data"))
    .unwrap();
    task.write_memory(offsets_addr, offsets.as_bytes()).expect("write transaction offsets");
    binder_transaction_data_sg {
        transaction_data: binder_transaction_data {
            code,
            target: binder_transaction_data__bindgen_ty_1 { handle: target_handle.into() },
            data_size: data_bytes.len() as u64,
            offsets_size: std::mem::size_of_val(offsets) as u64,
            data: binder_transaction_data__bindgen_ty_2 {
                ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                    buffer: data_addr.ptr() as u64,
                    offsets: offsets_addr.ptr() as u64,
                },
            },
            ..binder_transaction_data::default()
        },
        buffers_size,
    }
}

fn make_fd_array_tx_sg(
    task: &CurrentTask,
    target_handle: Handle,
    code: u32,
    fd: FdNumber,
) -> binder_transaction_data_sg {
    let parent_buf_addr = map_memory(task, UserAddress::default(), *PAGE_SIZE);
    let raw_fd = fd.raw() as u32;
    task.write_object(UserRef::new(parent_buf_addr), &raw_fd).expect("write fd array entry");

    let mut data_bytes = Vec::new();
    let ptr_offset = data_bytes.len() as binder_uintptr_t;
    data_bytes.extend(
        binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            flags: 0,
            buffer: parent_buf_addr.ptr() as u64,
            length: std::mem::size_of::<u32>() as u64,
            parent: 0,
            parent_offset: 0,
        }
        .as_bytes(),
    );
    let fda_offset = data_bytes.len() as binder_uintptr_t;
    data_bytes.extend(
        binder_fd_array_object {
            hdr: binder_object_header { type_: BINDER_TYPE_FDA },
            pad: 0,
            num_fds: 1,
            parent: 0,
            parent_offset: 0,
        }
        .as_bytes(),
    );
    make_object_tx_sg(
        task,
        target_handle,
        code,
        &data_bytes,
        &[ptr_offset, fda_offset],
        std::mem::size_of::<binder_uintptr_t>() as u64,
    )
}

#[fuchsia::test]
async fn selinux_set_context_mgr_denial_preserves_eacces() {
    spawn_kernel_with_selinux_and_run(async |current_task, _security_server| {
        load_enforcing_minimal_policy(current_task);

        let device = BinderDevice::default();
        let denied_mgr = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_DENIED_CTX,
        );
        let err = device
            .ioctl(
                denied_mgr.task(),
                &denied_mgr.proc,
                None,
                uapi::BINDER_SET_CONTEXT_MGR,
                UserAddress::NULL.into(),
                Vec::new(),
            )
            .expect_err("BINDER_SET_CONTEXT_MGR without set_context_mgr must fail");
        assert_eq!(err, errno!(EACCES));

        let allowed_mgr = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_UNCONFINED_CTX,
        );
        device
            .ioctl(
                allowed_mgr.task(),
                &allowed_mgr.proc,
                None,
                uapi::BINDER_SET_CONTEXT_MGR,
                UserAddress::NULL.into(),
                Vec::new(),
            )
            .expect("BINDER_SET_CONTEXT_MGR with set_context_mgr must succeed");
    })
    .await;
}

#[fuchsia::test]
async fn selinux_transaction_call_and_impersonate_denials_report_eperm() {
    spawn_kernel_with_selinux_and_run(async |current_task, _security_server| {
        load_enforcing_minimal_policy(current_task);

        let device = BinderDevice::default();
        let receiver = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_UNCONFINED_CTX,
        );

        // 1. `binder { call }` denied on two-way and one-way `BC_TRANSACTION`: reports
        // `BR_FAILED_REPLY` with `ee.param == -EPERM`.
        let denied_caller = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_DENIED_CTX,
        );
        let call_handle = register_handle_for_test(&denied_caller, &receiver);

        for flags in [0, transaction_flags_TF_ONE_WAY] {
            let mut tx = make_empty_tx_sg(call_handle, 10);
            tx.transaction_data.flags = flags;
            assert_failed_eperm_transaction(&device, &denied_caller, current_task, tx);
        }

        // 2. `binder { impersonate }` denied when the calling task transitions away from the
        // open-time `binder_proc` domain: reports `BR_FAILED_REPLY` with `ee.param == -EPERM`.
        let imp_caller = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_UNCONFINED_CTX,
        );
        const IMP_OBJ_ADDR: UserAddress = UserAddress::const_from(0x03);
        let (_, imp_guard) =
            register_binder_object(&receiver.proc, IMP_OBJ_ADDR, (IMP_OBJ_ADDR + 1u64).unwrap());
        let imp_handle = imp_caller
            .proc
            .lock()
            .handles
            .insert_for_transaction(imp_guard, &mut RefCountActions::default_released());
        set_task_selinux_context(imp_caller.task(), SELINUX_DENIED_CTX);

        assert_failed_eperm_transaction(
            &device,
            &imp_caller,
            current_task,
            make_empty_tx_sg(imp_handle, 11),
        );

        // Restoring the open-time domain removes the impersonation check so the same transaction
        // succeeds.
        set_task_selinux_context(imp_caller.task(), SELINUX_UNCONFINED_CTX);
        device
            .handle_transaction(
                &imp_caller.context(current_task),
                &mut Vec::new(),
                make_empty_tx_sg(imp_handle, 12),
            )
            .expect("transaction in matching open-time domain must succeed");
    })
    .await;
}

#[fuchsia::test]
async fn selinux_transaction_transfer_file_denials_report_eperm() {
    spawn_kernel_with_selinux_and_run(async |current_task, _security_server| {
        load_enforcing_minimal_policy(current_task);

        let device = BinderDevice::default();
        // Both endpoints are `unconfined_t`, so `binder { call }` succeeds.
        let sender = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_UNCONFINED_CTX,
        );
        let receiver = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_UNCONFINED_CTX,
        );
        let target_handle = register_handle_for_test(&sender, &receiver);

        // Allocate a file under `source_t` so `unconfined_t` lacks `fd { use }` on it.
        let file_creator = create_task_with_security_context(
            current_task.kernel(),
            "file_creator",
            &SELINUX_DENIED_CTX.to_owned(),
        );
        let file = PanickingFile::new_file(&file_creator);
        file_creator.write().set_exiting(ExitStatus::Exit(0));
        let sender_fd = sender.task().add_file(file, FdFlags::CLOEXEC).expect("add file");

        // 1. `BINDER_TYPE_FD` denied by `fd { use }` reports `-EPERM`.
        let fd_bytes = struct_with_union_into_bytes!(binder_fd_object {
            hdr.type_: BINDER_TYPE_FD,
            pad_flags: 0,
            cookie: 0,
            __bindgen_anon_1.fd: sender_fd.raw() as u32,
        });
        let fd_tx = make_object_tx_sg(current_task, target_handle, 20, &fd_bytes, &[0], 0);
        assert_failed_eperm_transaction(&device, &sender, current_task, fd_tx);

        // 2. `BINDER_TYPE_FDA` denied by `fd { use }` reports `-EPERM`.
        let fda_tx = make_fd_array_tx_sg(current_task, target_handle, 21, sender_fd);
        assert_failed_eperm_transaction(&device, &sender, current_task, fda_tx);
    })
    .await;
}

#[fuchsia::test]
async fn selinux_reply_transfer_binder_and_file_denials_report_eperm() {
    spawn_kernel_with_selinux_and_run(async |current_task, _security_server| {
        load_enforcing_minimal_policy(current_task);

        let device = BinderDevice::default();

        let push_pending_pair = |caller: &BinderProcessFixture, replier: &BinderProcessFixture| {
            let trace_id = fuchsia_trace::Id::new();
            caller.thread.lock().reset_extended_error();
            caller.thread.lock().transactions.push(TransactionRole::Sender(TransactionSender {
                target_proc: replier.proc.identifier(),
                target_thread: Some(replier.thread.tid.clone()),
                is_alive: true,
                target_thread_handle: Some(replier.thread.thread.clone()),
                trace_id,
            }));
            replier.thread.lock().transactions.push(TransactionRole::Receiver {
                peer: WeakBinderPeer::new(&caller.proc, &caller.thread),
                trace_id,
            });
        };

        let assert_reply_denied_with_eperm =
            |caller: &BinderProcessFixture, replier: &BinderProcessFixture| {
                // Replier receives `BR_TRANSACTION_COMPLETE` with no recorded extended error
                // (`BR_OK`), and its incoming transaction frame is popped.
                assert_matches!(
                    replier.thread.lock().command_queue.pop_front(),
                    Some(QueuedCommand { command: Command::TransactionComplete, .. })
                );
                assert!(replier.thread.lock().transactions.is_empty());
                assert!(replier.thread.lock().take_extended_error().is_none());

                // Caller receives `BR_FAILED_REPLY` with `ee.param == -EPERM`.
                assert_matches!(
                    caller.thread.lock().command_queue.pop_front(),
                    Some(QueuedCommand { command: Command::FailedReply, .. })
                );
                assert!(caller.thread.lock().transactions.is_empty());
                let caller_ee = caller.thread.lock().take_extended_error().expect("extended error");
                assert_eq!(caller_ee.command, binder_driver_return_protocol_BR_FAILED_REPLY);
                assert_eq!(caller_ee.param, -(EPERM.error_code() as i32));
            };

        // 1. `binder { transfer }` denied on `BC_REPLY` carrying `BINDER_TYPE_BINDER` and
        // `BINDER_TYPE_HANDLE` (`source_t` lacks `transfer` to `unconfined_t`).
        let unconfined_caller = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_UNCONFINED_CTX,
        );
        let denied_replier = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_DENIED_CTX,
        );
        let handle_owner = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_UNCONFINED_CTX,
        );
        let registered_handle = register_handle_for_test(&denied_replier, &handle_owner);

        let binder_obj_bytes = struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_BINDER,
            flags: 0,
            cookie: 0x100,
            __bindgen_anon_1.binder: 0x10,
        });
        let binder_reply =
            make_object_tx_sg(current_task, Handle::ContextManager, 30, &binder_obj_bytes, &[0], 0);
        push_pending_pair(&unconfined_caller, &denied_replier);
        device
            .handle_reply(&denied_replier.context(current_task), &mut Vec::new(), binder_reply)
            .expect("handle_reply delivers failed reply to caller");
        assert_reply_denied_with_eperm(&unconfined_caller, &denied_replier);

        let handle_obj_bytes = struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: registered_handle.into(),
        });
        let handle_reply =
            make_object_tx_sg(current_task, Handle::ContextManager, 31, &handle_obj_bytes, &[0], 0);
        push_pending_pair(&unconfined_caller, &denied_replier);
        device
            .handle_reply(&denied_replier.context(current_task), &mut Vec::new(), handle_reply)
            .expect("handle_reply delivers failed reply to caller");
        assert_reply_denied_with_eperm(&unconfined_caller, &denied_replier);

        // 2. `fd { use }` denied on `BC_REPLY` carrying `BINDER_TYPE_FD` and `BINDER_TYPE_FDA`
        // (`source_t` caller lacks `fd { use }` on file allocated by `unconfined_t` replier).
        let denied_caller = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_DENIED_CTX,
        );
        let unconfined_replier = BinderProcessFixture::new_with_selinux_context(
            current_task,
            &device,
            SELINUX_UNCONFINED_CTX,
        );
        let file = PanickingFile::new_file(unconfined_replier.task());
        let replier_fd =
            unconfined_replier.task().add_file(file, FdFlags::CLOEXEC).expect("add file");

        let fd_obj_bytes = struct_with_union_into_bytes!(binder_fd_object {
            hdr.type_: BINDER_TYPE_FD,
            pad_flags: 0,
            cookie: 0,
            __bindgen_anon_1.fd: replier_fd.raw() as u32,
        });
        let fd_reply =
            make_object_tx_sg(current_task, Handle::ContextManager, 32, &fd_obj_bytes, &[0], 0);
        push_pending_pair(&denied_caller, &unconfined_replier);
        device
            .handle_reply(&unconfined_replier.context(current_task), &mut Vec::new(), fd_reply)
            .expect("handle_reply delivers failed reply to caller");
        assert_reply_denied_with_eperm(&denied_caller, &unconfined_replier);

        let fda_reply = make_fd_array_tx_sg(current_task, Handle::ContextManager, 33, replier_fd);
        push_pending_pair(&denied_caller, &unconfined_replier);
        device
            .handle_reply(&unconfined_replier.context(current_task), &mut Vec::new(), fda_reply)
            .expect("handle_reply delivers failed reply to caller");
        assert_reply_denied_with_eperm(&denied_caller, &unconfined_replier);
    })
    .await;
}
