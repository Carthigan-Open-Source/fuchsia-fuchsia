// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{
    BASE_ADDR, BinderProcessFixture, VMO_LENGTH, register_binder_object, send_two_way_transaction,
};
use crate::binder::{BinderDevice, OperationContext};
use crate::fs::BinderFs;
use crate::objects::{
    BinderObject, BinderObjectFlags, FlatBinderObject, Handle, LocalBinderObject, RefCountActions,
    TransactionData,
};
use crate::resource_accessor::ResourceAccessor;
use crate::shared_memory::{SharedMemory, TransactionBuffers};
use crate::thread::{
    BinderThread, BinderThreadState, Command, QueuedCommand, RegistrationState, TransactionError,
    TransactionRole, TransactionSender, WeakBinderPeer,
};
use assert_matches::assert_matches;
use starnix_core::mm::memory::MemoryObject;
use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt, PAGE_SIZE};
use starnix_core::security;
use starnix_core::task::{CurrentTask, ExitStatus};
use starnix_core::testing::*;
use starnix_core::vfs::{
    FdFlags, FdNumber, FileHandle, FileSystemOptions, VecOutputBuffer, WhatToMount,
};
use starnix_types::ownership::Releasable;
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::{EFAULT, EINVAL, ENOMEM, EPROTO};
use starnix_uapi::file_mode::mode;
use starnix_uapi::mount_flags::MountpointFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::union::struct_with_union_into_bytes;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::{
    BINDER_TYPE_FD, binder_driver_return_protocol_BR_DEAD_REPLY,
    binder_driver_return_protocol_BR_FAILED_REPLY, binder_driver_return_protocol_BR_OK,
    binder_extended_error, binder_fd_object, binder_transaction_data,
    binder_transaction_data__bindgen_ty_1, binder_transaction_data__bindgen_ty_2,
    binder_transaction_data__bindgen_ty_2__bindgen_ty_1, binder_transaction_data_sg,
    binder_uintptr_t, errno, transaction_flags_TF_ONE_WAY, uapi,
};
use std::sync::Arc;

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
        let looper_context = OperationContext {
            current_task: &looper_task,
            binder_proc: &proc_a.proc,
            binder_thread: &looper_thread,
            memory_accessor: looper_task.as_memory_accessor().expect("as_memory_accessor"),
        };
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
        let worker_context = OperationContext {
            current_task: &worker_task,
            binder_proc: &client.proc,
            binder_thread: &worker_thread,
            memory_accessor: worker_task.as_memory_accessor().expect("as_memory_accessor"),
        };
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
        let aux_context = OperationContext {
            current_task: &aux_task,
            binder_proc: &client.proc,
            binder_thread: &aux_thread,
            memory_accessor: aux_task.as_memory_accessor().expect("as_memory_accessor"),
        };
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
    const HOOKS_TESTS_BINARY_POLICY: &[u8] =
        include_bytes!("../../../lib/selinux/testdata/micro_policies/hooks_tests_policy");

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
